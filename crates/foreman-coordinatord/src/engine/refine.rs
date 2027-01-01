use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use foreman_contract::body::{
    AbsentSection, ForemanBlockProblem, ForemanBlockRead, ForemanLane, heading_matches, headings,
    normalize_lines, read_draft_foreman_block, section, valid_foreman_block,
};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::refine_measure::{unwrap_label, unwrap_lane_paths};
use foreman_protocol::{
    OpenPrRefinement, RefineAction, RefineBriefAction, RefineBriefPayload, RefineDisposition,
    RefineResult, is_valid_session_id,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::lanes::gate_status;
use super::{Admitted, Engine, Pass, Question, Start, log_declined};
use crate::config::{JudgeOverride, MAX_REFINE_ROUNDS};
use crate::error::{CoordError, CoordResult};
use crate::gates::{ChangeGate, GateHits, touched_file};
use crate::inspect::{FailedRefine, Progress};
use crate::judge::{
    Finding, JudgeError, JudgeFault, JudgeOutput, JudgeProfile, JudgeRole, Verdict, Verification,
    is_unchanged, parse_draft, parse_verification,
};
use crate::notify::{AlertReason, AlertStatus};
use crate::state::{Cap, VerifiedDraft, Work, WorkState};

/// Rules of `foremand` that the drafter can satisfy without a decision.
const MECHANICAL_RULES: [&str; 19] = [
    "refinement-path",
    "evidence-plan",
    "bug-evidence-plan",
    "intermittent-evidence",
    "scope-fanout",
    "callers-required",
    "architecture-callers",
    "architecture-usage",
    "architecture-alternatives",
    "architecture-commit-boundary",
    "selected-shape",
    "routine-shape",
    "performance-plan-missing",
    "performance-companion-missing",
    "performance-plan-orphan",
    "done-when-unmapped",
    "done-when-coverage-invalid",
    "done-when-post-merge-unbacked",
    "choice-contradiction",
];

/// Messages of `foremand` without a rule. An unknown or longer text matches none of them.
struct Messages {
    exact: &'static [&'static str],
    /// Texts up to their first parameter.
    parameterized: &'static [&'static str],
}

impl Messages {
    fn contain(&self, text: &str) -> bool {
        self.exact.contains(&text) || starts_with_any(text, self.parameterized)
    }
}

const MECHANICAL_FINDINGS: Messages = Messages {
    exact: &[
        "missing or empty Choices made",
        "missing Foreman",
        "Foreman needs one yaml fence",
        "draft Foreman must contain only lane",
        "draft lane must not declare not_before or deadline",
        "draft lane needs a quoted base SHA",
        "empty touches needs a Choices made bullet starting `Empty touches:` that explains why the lane edits no file",
        "draft contains HTML-escaped &lt; outside code; unescape the draft and apply again",
        "draft contains HTML-escaped &gt; outside code; unescape the draft and apply again",
        "draft contains HTML-escaped &amp; outside code; unescape the draft and apply again",
        "choices-after-decision: place new Choices bullets before the first dated subsection in Choices made",
        "Decisions needs dated Decision or recorded decision headings",
    ],
    parameterized: &[
        "invalid YAML: ",
        "invalid lane: ",
        "draft has an unclosed fence at line ",
        "unknown section: ",
        "duplicate section: ",
        "malformed decision heading: ",
        "read-only section changed: ",
        "missing existing choice: \"",
    ],
};

const DEFERRED_REASONS: Messages = Messages {
    exact: &["default branch SHA unavailable"],
    parameterized: &["stale issue body: expected revision "],
};

/// Refusals of a refinement of an open pull request that end when `foremand` or the pull request
/// catches up.
const MOVED_REASONS: [&str; 3] = [
    "open PR head moved",
    "open PR is armed for auto-merge",
    "running lane",
];

fn has_moved(reasons: &[String]) -> bool {
    let mut reasons = reasons.iter();
    reasons.any(|reason| MOVED_REASONS.contains(&reason.as_str()))
}

const ACTIVE_VERSION: u32 = 1;

/// Waits before the first, second and third retry after a fault of the judge.
const RETRY_DELAYS_SECS: [i64; 3] = [300, 1_800, 7_200];

/// Wakes that a draft leaves for its verification and for one stopped lane.
const DRAFT_HEADROOM: u32 = 2;

/// Wakes that a verification leaves for one stopped lane.
const VERIFY_HEADROOM: u32 = 1;

/// Payload of active work. Empty in rows of earlier releases.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ActiveWork {
    v: u32,
    lint_repairs: u32,
    /// The job that failed, while its retry waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<JudgeRole>,
    #[serde(default)]
    retry_count: u32,
    /// Unix seconds. Absent if the work is due.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_after: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_error_code: Option<JudgeFault>,
    /// The default-branch commit that the failed job read, while its retry waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<PendingDraft>,
}

/// A draft whose next job has no wake yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingDraft {
    markdown: String,
    sha256: String,
    base_sha: String,
    draft_round: u32,
    next: NextJob,
}

impl PendingDraft {
    fn is_current(&self, commit: &str) -> bool {
        self.base_sha == commit && is_unchanged(&self.markdown, &self.sha256)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "job", rename_all = "snake_case", deny_unknown_fields)]
enum NextJob {
    Verify {},
    /// Costs a lint repair.
    Repair {
        findings: Vec<Finding>,
    },
    /// Costs a draft round.
    Investigate {
        findings: Vec<Finding>,
    },
    /// Costs a draft round.
    Revise {
        findings: Vec<Finding>,
    },
}

impl NextJob {
    fn findings(&self) -> Option<&[Finding]> {
        match self {
            Self::Verify {} => None,
            Self::Repair { findings }
            | Self::Investigate { findings }
            | Self::Revise { findings } => Some(findings),
        }
    }
}

impl ActiveWork {
    /// Returns nothing for a payload that this release cannot read.
    fn read(work: Option<&Work>) -> Option<Self> {
        let Some(work) = work.filter(|work| !work.payload.is_empty()) else {
            return Some(Self {
                v: ACTIVE_VERSION,
                ..Self::default()
            });
        };
        serde_json::from_str::<Self>(&work.payload)
            .ok()
            .filter(Self::is_consistent)
    }

    fn is_consistent(&self) -> bool {
        let waits = self.retry_after.is_some();
        let has_retried = self.retry_count > 0;
        let pending = self.pending.as_ref();
        self.v == ACTIVE_VERSION
            && self.retry_count as usize <= RETRY_DELAYS_SECS.len()
            && self.phase.is_some() == waits
            && self.phase != Some(JudgeRole::Wake)
            && self.base_sha.is_some() == waits
            && self.last_error_code.is_some() == has_retried
            && (!waits || (has_retried && pending.is_none()))
            && pending.is_none_or(|draft| {
                (1..=MAX_REFINE_ROUNDS).contains(&draft.draft_round)
                    && draft.next.findings().is_none_or(|f| !f.is_empty())
            })
    }

    /// The same work once its next job starts. A crash after it leaves the work due.
    fn started(&self) -> Self {
        Self {
            phase: None,
            retry_after: None,
            base_sha: None,
            pending: None,
            ..self.clone()
        }
    }

    /// The faults of the judge that the retries count.
    fn faults(&self) -> Vec<String> {
        let Some(code) = self.last_error_code else {
            return Vec::new();
        };
        vec![
            format!("last_error_code: {}", <&str>::from(code)),
            format!("retry_count: {}", self.retry_count),
        ]
    }
}

#[derive(Clone, Copy)]
struct Round {
    draft_round: u32,
    lint_repairs_used: u32,
    profile: JudgeProfile,
}

impl Round {
    fn record(self, progress: &mut Progress) {
        progress.draft_round = self.draft_round;
        progress.lint_repairs_used = self.lint_repairs_used;
    }
}

/// The facts that a verifier session holds for. Any other fact needs a full verification.
#[derive(Clone, PartialEq, Eq)]
struct VerifierBinding {
    issue_revision: String,
    base_sha: String,
    profile: JudgeProfile,
    judge: JudgeOverride,
}

/// The session of the latest verification. It is never stored, so a restart verifies in full.
struct VerifierSession {
    id: String,
    binding: VerifierBinding,
    prior_findings: Vec<Finding>,
}

impl VerifierSession {
    fn after(
        review: &Review,
        id: Option<String>,
        binding: Option<VerifierBinding>,
    ) -> Option<Self> {
        let Review::Next(next) = review else {
            return None;
        };
        Some(Self {
            id: id.filter(|id| is_valid_session_id(id))?,
            binding: binding?,
            prior_findings: next.findings().unwrap_or_default().to_vec(),
        })
    }
}

/// The open pull request that a cycle refines its issue for.
pub(super) struct CycleScope {
    pub(super) open_pr: OpenPrRefinement,
    /// The base commit that the proof measured.
    pub(super) base_sha: String,
    /// The receipts of the cycles so far, for the judges.
    pub(super) context: Value,
}

/// One refinement of an issue.
pub(super) struct Job<'a> {
    pub(super) key: String,
    pub(super) cycle: Option<&'a CycleScope>,
}

impl Job<'_> {
    fn open_pr(&self) -> Option<&OpenPrRefinement> {
        self.cycle.map(|cycle| &cycle.open_pr)
    }

    const fn start(&self) -> Start {
        if self.cycle.is_some() {
            Start::Continuation
        } else {
            Start::New
        }
    }
}

/// How far a refinement came in this pass.
pub(super) enum Refined {
    /// It waits, or its end is recorded.
    Settled,
    /// The issue of a cycle has this revision now. The caller records it.
    Applied { revision: String },
    /// A cycle cannot go on. The caller records `work` and raises the alert.
    Held {
        status: AlertStatus,
        reason: AlertReason,
        work: Work,
    },
}

/// Why the daemon gives up on an issue revision, with what the founder needs to settle it.
struct Hold {
    status: AlertStatus,
    reason: AlertReason,
    founder_questions: Vec<String>,
    refusal_reasons: Vec<String>,
}

impl Hold {
    const fn new(status: AlertStatus, reason: AlertReason) -> Self {
        Self {
            status,
            reason,
            founder_questions: Vec::new(),
            refusal_reasons: Vec::new(),
        }
    }

    const fn decide(reason: AlertReason) -> Self {
        Self::new(AlertStatus::NeedsDecision, reason)
    }

    /// Puts marked founder calls first, so that a cut drops them last.
    fn asking(mut self, mut questions: Vec<String>) -> Self {
        questions.sort_by_key(|question| !names_founder(question));
        self.founder_questions = questions;
        self
    }

    fn because(mut self, reasons: Vec<String>) -> Self {
        self.refusal_reasons = reasons;
        self
    }
}

enum Outcome {
    Verified(VerifiedDraft),
    Held(Hold),
    /// A budget refused the next wake or the facts moved. The work stays open.
    Open,
}

enum Review {
    Next(NextJob),
    Accepted(VerifiedDraft),
    Held(Hold),
    Open,
}

/// What a refusal of the preview calls for. The greatest one of a mixed refusal wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Refusal {
    Repair,
    Defer,
    Hold,
    HoldForUi,
}

impl Refusal {
    fn of(result: &RefineResult) -> Self {
        let reasons = result.reasons.iter().map(|reason| {
            if DEFERRED_REASONS.contain(reason) {
                Self::Defer
            } else {
                Self::Hold
            }
        });
        let gaps = result.gaps.iter().map(|gap| Self::of_rule(&gap.rule));
        let findings = own_findings(result).map(|finding| {
            if MECHANICAL_FINDINGS.contain(finding) {
                Self::Repair
            } else {
                Self::Hold
            }
        });
        reasons
            .chain(gaps)
            .chain(findings)
            .max()
            .unwrap_or(Self::Hold)
    }

    fn of_rule(rule: &str) -> Self {
        if MECHANICAL_RULES.contains(&rule) {
            Self::Repair
        } else if rule == "draft-stale" {
            Self::Defer
        } else if starts_with_any(rule, &["design-needed", "visual-"]) {
            Self::HoldForUi
        } else {
            Self::Hold
        }
    }
}

fn starts_with_any(text: &str, starts: &[&str]) -> bool {
    starts.iter().any(|start| text.starts_with(start))
}

/// The findings that do not repeat a gap.
fn own_findings(result: &RefineResult) -> impl Iterator<Item = &String> {
    let repeats = |finding: &str| {
        let mut gaps = result.gaps.iter();
        gaps.any(|gap| finding == format!("{}: {}", gap.section.as_str(), gap.message))
    };
    result
        .findings
        .iter()
        .filter(move |finding| !repeats(finding))
}

enum DraftQuestions {
    None,
    Investigation(Vec<String>),
    /// The items that hold a founder call, or that are not known to be anything else.
    Founder(Vec<String>),
}

impl DraftQuestions {
    fn read(markdown: &str) -> Self {
        let lines = normalize_lines(markdown);
        let mut sections = headings(markdown);
        sections.retain(|heading| heading.level <= 2);
        let (mut questions, mut founder) = (Vec::new(), Vec::new());
        for (index, heading) in sections.iter().enumerate() {
            if heading.level != 2 || !heading_matches(&heading.text, "Open questions") {
                continue;
            }
            let end = sections
                .get(index + 1)
                .map_or(lines.len(), |next| next.line);
            let content = lines[heading.line + 1..end].join("\n");
            let content = content.trim();
            if ["none", "none."].contains(&content.to_ascii_lowercase().as_str()) {
                continue;
            }
            for item in logical_items(&lines[heading.line + 1..end]) {
                let asked: Option<Vec<_>> = item.iter().map(|line| investigation(line)).collect();
                match asked {
                    Some(asked) => questions.extend(asked),
                    None => founder.push(item.join(" ")),
                }
            }
        }
        if !founder.is_empty() {
            Self::Founder(founder)
        } else if questions.is_empty() {
            Self::None
        } else {
            Self::Investigation(questions)
        }
    }
}

fn is_list_item(line: &str) -> bool {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let markers: &[&str] = if rest.len() == line.len() {
        &["- ", "* ", "+ "]
    } else {
        &[". ", ") "]
    };
    starts_with_any(rest, markers)
}

/// The trimmed lines of each question. A wrapped line and a nested item belong to the item above
/// them. A line with a founder call starts its own item, so that no cut of a longer one drops it.
fn logical_items<T: AsRef<str>>(lines: &[T]) -> Vec<Vec<&str>> {
    let mut items: Vec<Vec<&str>> = Vec::new();
    let (mut item_indent, mut after_blank) = (0, false);
    for raw in lines.iter().map(AsRef::as_ref) {
        let line = raw.trim();
        if line.is_empty() {
            after_blank = true;
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        let is_nested = indent > item_indent;
        let starts = names_founder(line) || (!is_nested && (is_list_item(line) || after_blank));
        match items.last_mut() {
            Some(item) if !starts => item.push(line),
            _ => {
                items.push(vec![line]);
                item_indent = indent;
            }
        }
        after_blank = false;
    }
    items
}

/// Whether the text holds a `Founder call:` marker, also with emphasis.
fn names_founder(question: &str) -> bool {
    let plain = question.replace(['*', '_', '`'], "").to_ascii_lowercase();
    plain.match_indices("founder").any(|(start, word)| {
        let rest = &plain[start + word.len()..];
        !plain[..start].ends_with(char::is_alphanumeric)
            && rest.starts_with(char::is_whitespace)
            && rest
                .trim_start()
                .strip_prefix("call")
                .is_some_and(|tail| tail.trim_start().starts_with(':'))
    })
}

fn investigation(line: &str) -> Option<String> {
    let text = ["- ", "* ", "+ "]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
        .unwrap_or(line);
    let text = unwrap_label(text.trim_start());
    let (prefix, question) = text.split_once(':')?;
    let is_investigation = prefix.eq_ignore_ascii_case("Investigation");
    let is_question = !question.trim().is_empty() && !names_founder(question);
    (is_investigation && is_question).then(|| question.trim().to_owned())
}

fn investigate(questions: Vec<String>) -> impl Iterator<Item = Finding> {
    const CORRECTION: &str = "Answer this question from the repository.";
    questions
        .into_iter()
        .map(|question| finding(question, CORRECTION))
}

struct Subject<'a> {
    pass: &'a Pass,
    issue: &'a Admitted,
    job: &'a Job<'a>,
    cycle: Option<(&'static str, Value)>,
    guidance_path: Option<String>,
    brief: Value,
    commit: String,
}

impl Subject<'_> {
    fn context(&self) -> Value {
        let issue = &self.issue.live.issue;
        let mut context = json!({
            "repo": self.pass.snapshot.repo.repo,
            "main": self.commit,
            "issue": {
                "number": issue.number,
                "title": issue.title,
                "labels": issue.labels,
                "issue_type": issue.issue_type,
                "body": issue.body,
            },
            "brief": self.brief,
        });
        if let Some((key, cycle)) = &self.cycle {
            context[*key] = cycle.clone();
        }
        if let Some(path) = &self.guidance_path {
            context["guidance_path"] = json!(path);
        }
        context
    }

    /// Leaves out what the resumed session already read.
    fn followup_context(&self, prior_findings: &[Finding]) -> Value {
        json!({
            "repo": self.pass.snapshot.repo.repo,
            "main": self.commit,
            "issue": { "number": self.issue.number() },
            "prior_findings": prior_findings,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TouchAttribution {
    drafter: usize,
    verifier: usize,
    verifier_only: usize,
    /// The gates that the verifier's touches reach and the drafter's touches do not.
    gates: GateHits,
}

impl TouchAttribution {
    fn new(gate: &ChangeGate, drafter: &[String], verifier: &[String]) -> Self {
        let files = |touches: &[String]| -> BTreeSet<String> {
            touches.iter().filter_map(|t| touched_file(t)).collect()
        };
        let hits = |touches: &[String]| gate.hits(touches.iter().map(String::as_str));
        let (drafted, verified) = (files(drafter), files(verifier));
        let (known, found) = (hits(drafter), hits(verifier));
        Self {
            drafter: drafted.len(),
            verifier: verified.len(),
            verifier_only: verified.difference(&drafted).count(),
            gates: GateHits {
                visual: found.visual && !known.visual,
                migration: found.migration && !known.migration,
            },
        }
    }
}

fn log_retry(subject: &Subject<'_>, active: &ActiveWork) {
    if let Some(base) = &active.base_sha {
        tracing::info!(
            target: "foreman_coordinatord::refine",
            issue = subject.issue.number(),
            retry_count = active.retry_count,
            base_moved = *base != subject.commit,
            "retries a refinement"
        );
    }
}

fn log_verification(
    subject: &Subject<'_>,
    round: Round,
    drafter: &[String],
    verification: &Verification,
) {
    let touches = TouchAttribution::new(&subject.pass.gate, drafter, &verification.touches);
    tracing::info!(
        target: "foreman_coordinatord::refine",
        issue = subject.issue.number(),
        draft_round = round.draft_round,
        coordinator_route = "unattended_judge",
        verdict = match verification.verdict {
            Verdict::Pass => "pass",
            Verdict::Revise => "revise",
        },
        findings_count = verification.findings.len(),
        drafter_touches_count = touches.drafter,
        verifier_touches_count = touches.verifier,
        verifier_only_touches_count = touches.verifier_only,
        verifier_only_gate_hit = touches.gates.visual || touches.gates.migration,
        verifier_only_visual_gate_hit = touches.gates.visual,
        verifier_only_migration_gate_hit = touches.gates.migration,
        founder_questions = verification.founder_questions,
        investigation_questions = verification.investigation_questions,
        lint_repairs_used = round.lint_repairs_used,
        "verified a draft"
    );
}

fn finding(evidence: impl Into<String>, correction: &str) -> Finding {
    Finding {
        quote: String::new(),
        evidence: evidence.into(),
        correction: correction.to_owned(),
    }
}

/// What each finding reports, for a founder who does not see the draft.
fn evidence(findings: &[Finding]) -> Vec<String> {
    let text = |finding: &Finding| {
        let texts = [&finding.evidence, &finding.correction, &finding.quote];
        texts.into_iter().find(|text| !text.is_empty()).cloned()
    };
    findings.iter().filter_map(text).collect()
}

fn gated_touches<'a>(
    gate: &ChangeGate,
    touches: impl Iterator<Item = &'a String> + Clone,
) -> Option<Hold> {
    let status = gate_status(gate.check(touches.clone().map(String::as_str)))?;
    let is_gated = |touch: &&String| gate.check([touch.as_str()]).is_some();
    let paths: BTreeSet<_> = touches.filter(is_gated).cloned().collect();
    let hold = Hold::new(status, AlertReason::GatedTouches);
    Some(hold.because(paths.into_iter().collect()))
}

fn draft_lane(markdown: &str) -> Result<ForemanLane, String> {
    match read_draft_foreman_block(&unwrap_lane_paths(markdown)) {
        ForemanBlockRead::Absent {
            section: AbsentSection::Missing,
        } => Err("The draft has no `## Foreman` section.".to_owned()),
        ForemanBlockRead::Absent {
            section: AbsentSection::WithoutFence,
        } => Err("The `## Foreman` section has no complete `yaml` fence.".to_owned()),
        ForemanBlockRead::Invalid {
            problem:
                ForemanBlockProblem::Yaml { message } | ForemanBlockProblem::Schema { message, .. },
            ..
        } => Err(format!("The `## Foreman` block is invalid: {message}")),
        ForemanBlockRead::Valid { block, .. } => block
            .lane
            .ok_or_else(|| "The `## Foreman` block has no `lane`.".to_owned()),
    }
}

fn refusals(result: &RefineResult) -> Vec<Finding> {
    let gaps = result.gaps.iter().map(|gap| &gap.message);
    let messages = result
        .reasons
        .iter()
        .chain(own_findings(result))
        .chain(gaps);
    messages
        .map(|message| finding(message, "Resolve this refusal of the preview."))
        .collect()
}

fn hold_draft(subject: &Subject<'_>, hold: Hold, progress: &Progress) -> Outcome {
    tracing::info!(
        target: "foreman_coordinatord::refine",
        issue = subject.issue.number(),
        draft_round = progress.draft_round,
        lint_repairs_used = progress.lint_repairs_used,
        hold_reason = <&str>::from(hold.reason),
        "held a draft"
    );
    Outcome::Held(hold)
}

fn active_work(issue: &Admitted, key: &str, active: &ActiveWork) -> Work {
    Work {
        key: key.to_owned(),
        issue: issue.number(),
        state: WorkState::Active,
        payload: json!(active).to_string(),
    }
}

fn malformed_lane(problem: String) -> Review {
    let correction = "Correct the `## Foreman` block as `brief.template` shows.";
    Review::Next(NextJob::Repair {
        findings: vec![finding(problem, correction)],
    })
}

fn question(
    subject: &Subject<'_>,
    active: &ActiveWork,
    (pending, session): (Option<&PendingDraft>, Option<&VerifierSession>),
    round: Round,
) -> Question {
    let mut context = subject.context();
    let (mut role, mut headroom) = (JudgeRole::Drafter, DRAFT_HEADROOM);
    let mut resume_session_id = None;
    if let Some(draft) = pending {
        let markdown = &draft.markdown;
        if let Some(findings) = draft.next.findings() {
            context["correction"] = json!({ "draft_markdown": markdown, "findings": findings });
        } else {
            if let Some(session) = session {
                context = subject.followup_context(&session.prior_findings);
                resume_session_id = Some(session.id.clone());
            }
            context["draft_markdown"] = json!(markdown);
            (role, headroom) = (JudgeRole::Verifier, VERIFY_HEADROOM);
        }
    }
    Question {
        role,
        start: subject.job.start(),
        profile: round.profile,
        context,
        resume_session_id,
        work: Some(active_work(
            subject.issue,
            &subject.job.key,
            &active.started(),
        )),
        headroom,
    }
}

fn verified(
    subject: &Subject<'_>,
    draft: &PendingDraft,
    answer: Value,
    round: Round,
) -> CoordResult<Review> {
    let verification = parse_verification(answer)?;
    let lane = match draft_lane(&draft.markdown) {
        Ok(lane) => lane,
        Err(problem) => return Ok(malformed_lane(problem)),
    };
    log_verification(subject, round, &lane.touches, &verification);
    let touches = lane.touches.iter().chain(&verification.touches);
    if let Some(hold) = gated_touches(&subject.pass.gate, touches) {
        return Ok(Review::Held(hold));
    }
    let asks_founder = verification.questions.iter().any(|q| names_founder(q));
    let mut findings = verification.findings;
    if verification.founder_questions || asks_founder {
        let hold = Hold::decide(AlertReason::FounderQuestions);
        let hold = hold
            .asking(verification.questions)
            .because(evidence(&findings));
        return Ok(Review::Held(hold));
    }
    if verification.investigation_questions {
        findings.extend(investigate(verification.questions));
        return Ok(Review::Next(NextJob::Investigate { findings }));
    }
    if verification.verdict == Verdict::Revise {
        return Ok(Review::Next(NextJob::Revise { findings }));
    }
    Ok(Review::Accepted(VerifiedDraft {
        markdown: draft.markdown.clone(),
        sha256: draft.sha256.clone(),
        revision: subject.issue.live.revision.clone(),
    }))
}

impl Engine {
    pub(super) async fn refine_candidates(&self, pass: &Pass) -> CoordResult<()> {
        if !self.allows(Start::New) || pass.snapshot.plan.refinement.candidates.is_empty() {
            return Ok(());
        }
        for entry in self.services.refine_next().await?.next {
            if entry.disposition == RefineDisposition::Skip {
                continue;
            }
            let Some(issue) = self.admitted(entry.issue, &pass.repo_config).await? else {
                continue;
            };
            if entry.disposition == RefineDisposition::Refresh {
                self.refresh(pass, &issue).await?;
            } else {
                let job = Job {
                    key: format!("refine:{}:{}", issue.number(), issue.live.revision),
                    cycle: None,
                };
                Box::pin(self.refine(pass, &issue, &job)).await?;
            }
        }
        Ok(())
    }

    async fn refresh(&self, pass: &Pass, issue: &Admitted) -> CoordResult<()> {
        let lane = valid_foreman_block(&issue.live.issue.body).and_then(|block| block.lane);
        let touches = lane.iter().flat_map(|lane| &lane.touches);
        if let Some(status) = gate_status(pass.gate.check(touches.map(String::as_str))) {
            let gated = (status, AlertReason::GatedTouches);
            return self.hold(issue, "refine", gated).await;
        }
        if !self.episode_is_active(issue).await? {
            return self.hold_inactive_episode(issue).await;
        }
        let refresh = self
            .services
            .refine_refresh(issue.number(), &issue.live.revision);
        let result = self.admit_action(Start::New, refresh).await?;
        tracing::info!(issue = issue.number(), action = ?result.action, "refreshed the issue");
        Ok(())
    }

    pub(super) async fn refine(
        &self,
        pass: &Pass,
        issue: &Admitted,
        job: &Job<'_>,
    ) -> CoordResult<Refined> {
        let known = self.state.work(&job.key).await?;
        let (draft, progress) = match known.as_ref().map(|work| work.state) {
            Some(WorkState::Done | WorkState::Failed) => return Ok(Refined::Settled),
            Some(WorkState::Verified) => {
                let Some(draft) = known.as_ref().and_then(stored_draft) else {
                    return self.settle_corrupt(issue, job, "verified draft").await;
                };
                (draft, Progress::default())
            }
            Some(WorkState::Active) | None => {
                let Some(active) = ActiveWork::read(known.as_ref()) else {
                    return self.settle_corrupt(issue, job, "active work").await;
                };
                if active.retry_after.is_some_and(|at| self.now() < at) {
                    return Ok(Refined::Settled);
                }
                match Box::pin(self.prepare(pass, issue, (job, active))).await? {
                    Ok(verified) => verified,
                    Err(ended) => return Ok(ended),
                }
            }
        };
        Box::pin(self.apply(issue, (job, progress), &draft)).await
    }

    async fn settle_corrupt(
        &self,
        issue: &Admitted,
        job: &Job<'_>,
        what: &str,
    ) -> CoordResult<Refined> {
        tracing::warn!(
            target: "foreman_coordinatord::refine",
            issue = issue.number(),
            hold_reason = <&str>::from(AlertReason::CorruptWork),
            "held a draft"
        );
        let hold = Hold::decide(AlertReason::CorruptWork);
        let hold = hold.because(vec![format!("the stored {what} cannot be read")]);
        self.give_up(issue, (job, Progress::default()), hold).await
    }

    /// Ends the work on an issue revision, together with the alert that says why. The work of a
    /// cycle ends with the cycle instead.
    async fn give_up(
        &self,
        issue: &Admitted,
        (job, progress): (&Job<'_>, Progress),
        hold: Hold,
    ) -> CoordResult<Refined> {
        let now = self.now();
        let details = (&hold.founder_questions[..], &hold.refusal_reasons[..]);
        let failed = FailedRefine::new(hold.reason, details, progress, now);
        let work = Work {
            key: job.key.clone(),
            issue: issue.number(),
            state: WorkState::Failed,
            payload: json!(failed).to_string(),
        };
        if job.cycle.is_some() {
            return Ok(Refined::Held {
                status: hold.status,
                reason: hold.reason,
                work,
            });
        }
        let source = format!("refine:{}", issue.number());
        let alert = issue.alert(hold.status, source, &issue.live.revision);
        let alert = alert.reason(hold.reason);
        self.state.settle_work([work], Some(alert), now).await?;
        Ok(Refined::Settled)
    }

    async fn settle(
        &self,
        issue: &Admitted,
        key: &str,
        (state, payload): (WorkState, String),
    ) -> CoordResult<()> {
        let work = Work {
            key: key.to_owned(),
            issue: issue.number(),
            state,
            payload,
        };
        Ok(self.state.settle_work([work], None, self.now()).await?)
    }

    async fn prepare(
        &self,
        pass: &Pass,
        issue: &Admitted,
        (job, mut active): (&Job<'_>, ActiveWork),
    ) -> CoordResult<Result<(VerifiedDraft, Progress), Refined>> {
        if !self.episode_is_active(issue).await? {
            self.hold_inactive_episode(issue).await?;
            return Ok(Err(Refined::Settled));
        }
        let subject = match self.briefed(pass, issue, job).await? {
            Ok(subject) => subject,
            Err(ended) => return Ok(Err(ended)),
        };
        log_retry(&subject, &active);
        let mut progress = Progress {
            base_sha: Some(subject.commit.clone()),
            ..Progress::default()
        };
        let judged = match unreadable_guidance(&subject).await {
            Ok(None) => {
                Box::pin(self.draft_and_verify(&subject, (&mut active, &mut progress))).await
            }
            Ok(Some(hold)) => Ok(hold_draft(&subject, hold, &progress)),
            Err(error) => {
                (active.phase, active.pending) = (Some(JudgeRole::Drafter), None);
                Err(error.into())
            }
        };
        match judged {
            Ok(Outcome::Verified(draft)) => {
                let payload = serde_json::to_string(&draft)
                    .map_err(|error| CoordError::answer("judge", error))?;
                self.settle(issue, &job.key, (WorkState::Verified, payload))
                    .await?;
                Ok(Ok((draft, progress)))
            }
            Ok(Outcome::Held(hold)) => Ok(Err(self.give_up(issue, (job, progress), hold).await?)),
            Ok(Outcome::Open) => Ok(Err(Refined::Settled)),
            Err(CoordError::Judge(error)) => {
                let Some(fault) = error.fault() else {
                    return Err(error.into());
                };
                log_declined(issue.number(), "refinement", &error);
                active.last_error_code = Some(fault);
                active.base_sha = Some(subject.commit);
                let waiting = self.retry_later(issue, (job, progress), active);
                Ok(Err(waiting.await?))
            }
            Err(error) => Err(error),
        }
    }

    /// What the judges read, or how a refused brief ends the work.
    async fn briefed<'a>(
        &self,
        pass: &'a Pass,
        issue: &'a Admitted,
        job: &'a Job<'a>,
    ) -> CoordResult<Result<Subject<'a>, Refined>> {
        let answer = self
            .services
            .refine_brief(issue.number(), job.open_pr())
            .await?;
        let Some(brief) = answer
            .brief
            .filter(|_| answer.action == RefineBriefAction::Brief)
        else {
            log_declined(issue.number(), "brief", &answer.reasons.join("; "));
            if job.cycle.is_none() || has_moved(&answer.reasons) {
                return Ok(Err(Refined::Settled));
            }
            let hold = Hold::decide(AlertReason::PreviewRefused).because(answer.reasons);
            let held = self.give_up(issue, (job, Progress::default()), hold);
            return Ok(Err(held.await?));
        };
        let mut subject = subject((pass, issue, job), brief)?;
        if let Some((_, cycles)) = self.cycling_check() {
            if let Some(cycle) = job.cycle {
                let context = self.cycle_context(cycle).await?;
                subject.cycle = Some((cycles.format.context_key(), context));
            }
            subject.guidance_path = cycles.guidance_path;
        }
        Ok(Ok(subject))
    }

    /// Schedules the next retry, or settles the work if no retry or no wake for one is left.
    async fn retry_later(
        &self,
        issue: &Admitted,
        (job, progress): (&Job<'_>, Progress),
        mut active: ActiveWork,
    ) -> CoordResult<Refined> {
        let (used, _) = self.state.issue_spent(issue.number()).await?;
        let left = self.config.budgets.max_wakes_per_issue.saturating_sub(used);
        let delay = RETRY_DELAYS_SECS.get(active.retry_count as usize);
        let hold = match delay {
            None => Some(Hold::decide(AlertReason::JudgeRetriesExhausted)),
            Some(_) if left <= DRAFT_HEADROOM => Some(Hold::new(
                AlertStatus::BudgetExhausted,
                AlertReason::WakesExhausted,
            )),
            Some(delay) => {
                active.retry_count += 1;
                active.retry_after = Some(self.now() + delay);
                None
            }
        };
        tracing::warn!(
            target: "foreman_coordinatord::refine",
            issue = issue.number(),
            retry_count = active.retry_count,
            retry_after = active.retry_after,
            last_error_code = active.last_error_code.map(<&str>::from),
            is_settled = hold.is_some(),
            "a judge failed"
        );
        if let Some(hold) = hold {
            let hold = hold.because(active.faults());
            return self.give_up(issue, (job, progress), hold).await;
        }
        let waiting = (WorkState::Active, json!(active).to_string());
        self.settle(issue, &job.key, waiting).await?;
        Ok(Refined::Settled)
    }

    fn profile(&self, active: &ActiveWork, draft_round: u32) -> JudgeProfile {
        let was_unfit = active.retry_count > 0
            && matches!(
                active.last_error_code,
                Some(JudgeFault::TimedOut | JudgeFault::InvalidAnswer)
            );
        let is_last = draft_round >= self.config.budgets.max_refine_rounds;
        if self.config.fallback_judge.is_some() && (is_last || was_unfit) {
            JudgeProfile::Fallback
        } else {
            JudgeProfile::Primary
        }
    }

    /// Charges the job of `pending`, or returns the cap that forbids it.
    fn charge(
        &self,
        spent: Round,
        active: &ActiveWork,
        pending: Option<&PendingDraft>,
    ) -> Result<Round, AlertReason> {
        let Some(draft) = pending else {
            return Ok(spent);
        };
        let (rounds, repairs) = match draft.next {
            NextJob::Verify {} => return Ok(spent),
            NextJob::Repair { .. } => (0, 1),
            NextJob::Investigate { .. } | NextJob::Revise { .. } => (1, 0),
        };
        let draft_round = spent.draft_round.saturating_add(rounds);
        let lint_repairs_used = spent.lint_repairs_used.saturating_add(repairs);
        let budgets = self.config.budgets;
        let is_over_rounds = draft_round > budgets.max_refine_rounds;
        match draft.next {
            NextJob::Investigate { .. } if is_over_rounds => {
                Err(AlertReason::InvestigationQuestions)
            }
            NextJob::Revise { .. } if is_over_rounds => Err(AlertReason::RevisionsExhausted),
            _ if lint_repairs_used > budgets.max_lint_repairs => {
                Err(AlertReason::LintRepairsExhausted)
            }
            _ if is_over_rounds => Err(AlertReason::RevisionsExhausted),
            _ => Ok(Round {
                draft_round,
                lint_repairs_used,
                profile: self.profile(active, draft_round),
            }),
        }
    }

    fn verifier_binding(
        &self,
        subject: &Subject<'_>,
        profile: JudgeProfile,
    ) -> Option<VerifierBinding> {
        Some(VerifierBinding {
            issue_revision: subject.issue.live.revision.clone(),
            base_sha: subject.commit.clone(),
            profile,
            judge: self.judge.model_choice(profile)?,
        })
    }

    /// Runs one job. Returns nothing if its session did not continue, whatever was answered.
    async fn ask_or_reject_resume(
        &self,
        issue: &Admitted,
        question: Question,
        checkout: (&str, &PathBuf),
    ) -> CoordResult<Option<Result<JudgeOutput, Cap>>> {
        let resumed = question.resume_session_id.clone();
        let reason = match self.ask(issue, question, checkout).await {
            Ok(Ok(output)) if resumed.is_some() && output.session_id != resumed => {
                "another session answered".to_owned()
            }
            Err(CoordError::Judge(JudgeError::ResumeFailed(reason))) if resumed.is_some() => reason,
            answer => return answer.map(Some),
        };
        log_declined(issue.number(), "verifier follow-up", &reason);
        Ok(None)
    }

    async fn draft_and_verify(
        &self,
        subject: &Subject<'_>,
        (active, progress): (&mut ActiveWork, &mut Progress),
    ) -> CoordResult<Outcome> {
        let stored = active.pending.take();
        let mut pending = stored.filter(|draft| draft.is_current(&subject.commit));
        let mut session: Option<VerifierSession> = None;
        loop {
            let draft_round = pending.as_ref().map_or(1, |draft| draft.draft_round);
            let spent = Round {
                draft_round,
                lint_repairs_used: active.lint_repairs,
                profile: self.profile(active, draft_round),
            };
            spent.record(progress);
            let findings = pending.as_ref().and_then(|draft| draft.next.findings());
            let causes = evidence(findings.unwrap_or_default());
            let round = match self.charge(spent, active, pending.as_ref()) {
                Ok(round) => round,
                Err(reason) => {
                    let hold = Hold::decide(reason).because(causes);
                    return Ok(hold_draft(subject, hold, progress));
                }
            };
            let before = active.clone();
            active.lint_repairs = round.lint_repairs_used;
            round.record(progress);
            let binding = self.verifier_binding(subject, round.profile);
            session = session.filter(|session| binding.as_ref() == Some(&session.binding));
            let job = (pending.as_ref(), session.as_ref());
            let question = question(subject, active, job, round);
            let role = question.role;
            active.phase = Some(role);
            let checkout = (subject.commit.as_str(), &subject.pass.source);
            let asked = self.ask_or_reject_resume(subject.issue, question, checkout);
            let Some(answer) = asked.await? else {
                session = None;
                continue;
            };
            let output = match answer {
                Ok(output) => output,
                Err(Cap::DailyWakes) => {
                    self.defer(subject.issue, &subject.job.key, before, pending)
                        .await?;
                    return Ok(Outcome::Open);
                }
                Err(Cap::IssueWakes | Cap::LaneAttempts) => {
                    spent.record(progress);
                    let status = AlertStatus::BudgetExhausted;
                    let hold = Hold::new(status, AlertReason::WakesExhausted)
                        .because([before.faults(), causes].concat());
                    return Ok(hold_draft(subject, hold, progress));
                }
            };
            let (markdown, review) = match pending {
                Some(draft) if role == JudgeRole::Verifier => {
                    let review = verified(subject, &draft, output.value, round)?;
                    (draft.markdown, review)
                }
                _ => {
                    let markdown = parse_draft(output.value)?;
                    let review = self.review(subject, &markdown).await?;
                    (markdown, review)
                }
            };
            if role == JudgeRole::Verifier {
                session = VerifierSession::after(&review, output.session_id, binding);
            }
            pending = match review {
                Review::Next(next) => Some(PendingDraft {
                    sha256: sha256_hex(markdown.as_bytes()),
                    markdown,
                    base_sha: subject.commit.clone(),
                    draft_round: round.draft_round,
                    next,
                }),
                Review::Accepted(draft) => return Ok(Outcome::Verified(draft)),
                Review::Open => return Ok(Outcome::Open),
                Review::Held(hold) => return Ok(hold_draft(subject, hold, progress)),
            };
        }
    }

    /// Keeps a draft for the next day, together with the alert. Work without one stays as stored.
    async fn defer(
        &self,
        issue: &Admitted,
        key: &str,
        active: ActiveWork,
        pending: Option<PendingDraft>,
    ) -> CoordResult<()> {
        if pending.is_none() {
            return self.report_exhausted(issue, Cap::DailyWakes).await;
        }
        let deferred = ActiveWork {
            pending,
            ..active.started()
        };
        let work = active_work(issue, key, &deferred);
        let alert = self.exhausted_alert(issue, Cap::DailyWakes);
        self.state
            .settle_work([work], Some(alert), self.now())
            .await?;
        Ok(())
    }

    async fn review(&self, subject: &Subject<'_>, markdown: &str) -> CoordResult<Review> {
        let lane = draft_lane(markdown);
        if let Ok(lane) = &lane
            && let Some(hold) = gated_touches(&subject.pass.gate, lane.touches.iter())
        {
            return Ok(Review::Held(hold));
        }
        match DraftQuestions::read(markdown) {
            DraftQuestions::None => {}
            DraftQuestions::Founder(questions) => {
                let hold = Hold::decide(AlertReason::FounderQuestions);
                return Ok(Review::Held(hold.asking(questions)));
            }
            DraftQuestions::Investigation(questions) => {
                let findings = investigate(questions).collect();
                return Ok(Review::Next(NextJob::Investigate { findings }));
            }
        }
        if let Err(problem) = lane {
            return Ok(malformed_lane(problem));
        }
        self.preview(subject, markdown).await
    }

    async fn preview(&self, subject: &Subject<'_>, markdown: &str) -> CoordResult<Review> {
        let number = subject.issue.number();
        let revision = &subject.issue.live.revision;
        let result = self
            .services
            .refine_preview(number, (markdown, revision), subject.job.open_pr())
            .await?;
        if result.action == RefineAction::Applied {
            return Ok(Review::Next(NextJob::Verify {}));
        }
        let findings = refusals(&result);
        let messages = evidence(&findings);
        let has_moved = subject.job.cycle.is_some() && has_moved(&result.reasons);
        log_declined(number, "preview", &messages.join("; "));
        let held =
            |status| Review::Held(Hold::new(status, AlertReason::PreviewRefused).because(messages));
        Ok(match Refusal::of(&result) {
            _ if has_moved => Review::Open,
            Refusal::Repair => Review::Next(NextJob::Repair { findings }),
            Refusal::Defer => Review::Open,
            Refusal::Hold => held(AlertStatus::NeedsDecision),
            Refusal::HoldForUi => held(AlertStatus::UiQaRequired),
        })
    }

    async fn apply(
        &self,
        issue: &Admitted,
        (job, progress): (&Job<'_>, Progress),
        draft: &VerifiedDraft,
    ) -> CoordResult<Refined> {
        let current = self.github.issue(issue.number()).await?;
        if let Some(cycle) = job.cycle {
            if current.revision != draft.revision && holds_draft(&current.issue.body, draft) {
                return Ok(Refined::Applied {
                    revision: current.revision,
                });
            }
            if !self.is_as_measured(cycle).await? {
                log_declined(issue.number(), "apply", &"the pull request moved");
                return Ok(Refined::Settled);
            }
        }
        let intact = is_unchanged(&draft.markdown, &draft.sha256)
            && current.open
            && current.revision == draft.revision
            && self.goal.admit(&current.issue).is_ok();
        let refusal = if !intact {
            vec!["the draft or the issue changed".to_owned()]
        } else if !self.episode_is_active(issue).await? {
            log_declined(issue.number(), "apply", &"the episode is not active");
            self.hold_inactive_episode(issue).await?;
            return Ok(Refined::Settled);
        } else {
            let action = self
                .services
                .refine_apply(issue.number(), draft, job.open_pr());
            match self.admit_action(job.start(), action).await {
                Ok(result) if result.action == RefineAction::Applied => {
                    return self.applied(issue, job, result.revision_after).await;
                }
                Ok(result) if job.cycle.is_some() && has_moved(&result.reasons) => {
                    return Ok(Refined::Settled);
                }
                Ok(result) => evidence(&refusals(&result)),
                Err(error) if error.is_refusal() => vec![error.to_string()],
                Err(error) => return Err(error),
            }
        };
        log_declined(issue.number(), "apply", &refusal.join("; "));
        let hold = Hold::decide(AlertReason::ApplyRefused).because(refusal);
        self.give_up(issue, (job, progress), hold).await
    }

    async fn applied(
        &self,
        issue: &Admitted,
        job: &Job<'_>,
        revision: Option<String>,
    ) -> CoordResult<Refined> {
        if job.cycle.is_some() {
            let revision = revision.unwrap_or_default();
            return Ok(Refined::Applied { revision });
        }
        let done = (WorkState::Done, String::new());
        self.settle(issue, &job.key, done).await?;
        Ok(Refined::Settled)
    }

    async fn is_as_measured(&self, cycle: &CycleScope) -> CoordResult<bool> {
        let pull = self.github.pull(cycle.open_pr.pr_number).await?;
        Ok(pull.is_open()
            && !pull.is_armed()
            && pull.head.sha == cycle.open_pr.head_sha
            && pull.base.sha.as_ref() == Some(&cycle.base_sha))
    }
}

/// Whether an issue body already has the lane and every choice of a verified draft, so that an
/// apply whose answer was lost is not repeated.
fn holds_draft(body: &str, draft: &VerifiedDraft) -> bool {
    let Some(live) = valid_foreman_block(body).and_then(|block| block.lane) else {
        return false;
    };
    let Ok(lane) = draft_lane(&draft.markdown) else {
        return false;
    };
    let choices = |text: &str| section(text, "Choices made").map(|section| section.content);
    let (Some(kept), Some(drafted)) = (choices(body), choices(&draft.markdown)) else {
        return false;
    };
    let kept: BTreeSet<_> = kept.lines().map(str::trim).collect();
    let mut drafted = drafted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    live.touches == lane.touches
        && live.reads.unwrap_or_default() == lane.reads.unwrap_or_default()
        && drafted.all(|line| kept.contains(line))
}

fn subject<'a>(
    (pass, issue, job): (&'a Pass, &'a Admitted, &'a Job<'a>),
    brief: RefineBriefPayload,
) -> CoordResult<Subject<'a>> {
    let commit = pass.snapshot.repo.default_sha.clone().unwrap_or_default();
    let is_current = foreman_protocol::is_sha40(&commit)
        && brief.main.len() >= 7
        && commit.starts_with(&brief.main)
        && brief.issue.number == issue.number();
    if !is_current {
        return Err(CoordError::answer(
            "foremand",
            "the brief is not about the current commit",
        ));
    }
    let mut brief = json!(brief);
    if let Some(fields) = brief.as_object_mut() {
        fields.remove("instructions");
        fields.remove("draft_path");
    }
    Ok(Subject {
        pass,
        issue,
        job,
        cycle: None,
        guidance_path: None,
        brief,
        commit,
    })
}

/// Why the judges cannot read the guidance at the commit, which has to be a file and no symbolic link.
async fn unreadable_guidance(subject: &Subject<'_>) -> Result<Option<Hold>, JudgeError> {
    let Some(path) = &subject.guidance_path else {
        return Ok(None);
    };
    let mut command = tokio::process::Command::new("git");
    command
        .args(["--literal-pathspecs", "--git-dir"])
        .arg(&subject.pass.source)
        .args(["ls-tree", "-z", "--full-tree", &subject.commit, "--", path])
        .kill_on_drop(true);
    let output = match tokio::time::timeout(Duration::from_secs(10), command.output()).await {
        Ok(Ok(output)) if output.status.success() => output.stdout,
        failed => return Err(JudgeError::Unavailable(format!("git ls-tree: {failed:?}"))),
    };
    let entry = String::from_utf8_lossy(&output);
    if entry.starts_with("100644 blob ") || entry.starts_with("100755 blob ") {
        return Ok(None);
    }
    let problem = format!("{path} is not a regular file at {}", subject.commit);
    Ok(Some(
        Hold::decide(AlertReason::CorruptWork).because(vec![problem]),
    ))
}

fn stored_draft(work: &Work) -> Option<VerifiedDraft> {
    serde_json::from_str(&work.payload).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use foreman_contract::config::parse_config;

    #[test]
    fn wrapped_investigations_are_not_founder_questions() {
        for (line, is_investigation) in [
            ("- Investigation: who calls it?", true),
            ("- **Investigation:** who calls it?", true),
            ("* **Investigation**: who calls it?", true),
            ("+ `Investigation:` who calls it?", true),
            ("__Investigation: who calls it?__", true),
            ("- **Investigation:**", false),
            ("- **Founder call:** which limit?", false),
            ("- **Investigation:** **Founder call:** which limit?", false),
            ("- **Which limit?**", false),
        ] {
            match DraftQuestions::read(&format!("## Open questions\n\n{line}\n")) {
                DraftQuestions::Investigation(asked) if is_investigation => {
                    assert_eq!(asked, ["who calls it?"], "{line}");
                }
                DraftQuestions::Founder(asked) if !is_investigation => assert_eq!(asked, [line]),
                _ => panic!("{line}"),
            }
        }
    }

    #[test]
    fn a_wrapped_question_is_one_item_and_stays_conservative() {
        for (section, items) in [
            (
                "- Founder call: Should\n  the first\n  trial\n  include\n  checks?\n- Founder call: Which region?",
                &[
                    "- Founder call: Should the first trial include checks?",
                    "- Founder call: Which region?",
                ][..],
            ),
            (
                "- Investigation: who calls it?\n  Founder call: which limit?",
                &["Founder call: which limit?"],
            ),
            (
                "- Investigation: who calls it?\n\n  Founder call: which\n  limit?\n  - ten",
                &["Founder call: which limit?", "- ten"],
            ),
            (
                "- Investigation: who\n  calls it?\n- Investigation: where?",
                &["- Investigation: who calls it?"],
            ),
            (
                "- Founder call: which\nlimit?\n\n  Per user?\n* Which page?",
                &["- Founder call: which limit? Per user?", "* Which page?"],
            ),
            (
                "- Which limit?\n  - ten\n  - twenty\n  - Founder call: or none?",
                &["- Which limit? - ten - twenty", "- Founder call: or none?"],
            ),
            (
                "  - Founder call: a?\n  - Founder call: b?",
                &["- Founder call: a?", "- Founder call: b?"],
            ),
            (
                "1. Which limit?\n2) Which\n   page?",
                &["1. Which limit?", "2) Which page?"],
            ),
            (
                "Which limit?\n\nWhich page?\nFounder call: c?",
                &["Which limit?", "Which page?", "Founder call: c?"],
            ),
        ] {
            match DraftQuestions::read(&format!("## Open questions\n\n{section}\n")) {
                DraftQuestions::Founder(asked) => assert_eq!(asked, items, "{section}"),
                _ => panic!("{section}"),
            }
        }
        for marker in ["", "- "] {
            let long = "é".repeat(200);
            let section = format!("- Investigation: {long}\n  {marker}Founder call: which limit?");
            let DraftQuestions::Founder(asked) =
                DraftQuestions::read(&format!("## Open questions\n\n{section}\n"))
            else {
                panic!("{section}");
            };
            let reason = AlertReason::FounderQuestions;
            let failed = FailedRefine::new(reason, (&asked, &[]), Progress::default(), 1);
            let kept = [format!("{marker}Founder call: which limit?")];
            assert_eq!(
                (&failed.founder_questions[..], failed.truncated),
                (&kept[..], false)
            );
        }
        let wrapped = "## Open questions\n\n- Investigation: a?\n\n- Investigation: b?\n";
        match DraftQuestions::read(wrapped) {
            DraftQuestions::Investigation(asked) => assert_eq!(asked, ["a?", "b?"]),
            _ => panic!("{wrapped}"),
        }
    }

    #[test]
    fn wrapped_touches_reach_the_gates_as_plain_paths() {
        for touches in ["[`web/a.tsx`]", "['**web/a.tsx**']", "\n    - `web/a.tsx`"] {
            let draft = format!(
                "## Foreman\n```yaml\nlane:\n  base: \"1111111\"\n  touches: {touches}\n  reads: []\n```\n"
            );
            assert_eq!(
                draft_lane(&draft).unwrap().touches,
                ["web/a.tsx"],
                "{touches}"
            );
        }
    }

    #[test]
    fn touches_and_gate_hits_are_attributed_to_the_verifier_alone() {
        let config = parse_config(
            "contract: 2\nareas: [web]\nmerge: { required_checks: [check] }\nvisual_qa:\n  scenario_dir: qa/scenarios\n  ui_paths:\n    - paths: ['web/app/**']\n      recipes: ['skills/verify-web#home']\n",
        )
        .unwrap();
        let gate = ChangeGate::new(&config, &["db/migrations/**".to_owned()]);
        let (ui, sql) = ("web/app/page.tsx", "db/migrations/2.sql");
        let [none, visual, migration, both] =
            [(false, false), (true, false), (false, true), (true, true)]
                .map(|(visual, migration)| GateHits { visual, migration });
        for (drafter, verifier, counts, gates) in [
            (&["a.rs"][..], &["a.rs", ui][..], (1, 2, 1), visual),
            (&["a.rs"], &[sql], (1, 1, 1), migration),
            (&["a.rs"], &[ui, sql], (1, 2, 2), both),
            (&["a.rs"], &["**"], (1, 1, 1), both),
            (&[sql], &[ui], (1, 1, 1), visual),
            (&[ui], &[sql], (1, 1, 1), migration),
            (&[ui], &["**"], (1, 1, 1), migration),
            (&["**"], &[ui, sql], (1, 2, 2), none),
            (&["a.rs", ui], &[ui], (2, 1, 0), none),
            (&[sql], &["db/migrations/3.sql"], (1, 1, 1), none),
            (&[ui, sql], &["a.rs"], (2, 1, 1), none),
            (&["a.rs"], &["a.rs", "b.rs"], (1, 2, 1), none),
            (&["a.rs"], &["a.rs"], (1, 1, 0), none),
            (&["a.rs#f"], &["a.rs"], (1, 1, 0), none),
            (&["a.rs"], &["a.rs#f"], (1, 1, 0), none),
            (&["a.rs#f"], &["a.rs#g"], (1, 1, 0), none),
            (
                &["a.rs#f", "a.rs#g"],
                &["b.rs", "b.rs", "b.rs#f"],
                (1, 1, 1),
                none,
            ),
            (
                &["a/b.rs"],
                &["./a/b.rs", "a//b.rs", "a/./b.rs", " a/b.rs #f"],
                (1, 1, 0),
                none,
            ),
            (&["./a/b.rs", " a//b.rs"], &["a/b.rs"], (1, 1, 0), none),
            (&["a/b.rs"], &["A/b.rs"], (1, 1, 1), none),
            (
                &["a/b.rs"],
                &["/a/b.rs", "../a/b.rs", "c/../a/b.rs"],
                (1, 3, 3),
                visual,
            ),
            (&["a.rs"], &["", "#f", "  "], (1, 0, 0), visual),
            (&["", "#f"], &["a.rs"], (0, 1, 1), none),
            (&["."], &["./", ".//."], (1, 1, 0), none),
            (&["a.rs"], &[], (1, 0, 0), none),
            (&[], &[ui], (0, 1, 1), visual),
            (&[], &[], (0, 0, 0), none),
        ] {
            let owned =
                |touches: &[&str]| touches.iter().map(|&t| t.to_owned()).collect::<Vec<_>>();
            let (drafter_files, verifier_files, verifier_only) = counts;
            assert_eq!(
                TouchAttribution::new(&gate, &owned(drafter), &owned(verifier)),
                TouchAttribution {
                    drafter: drafter_files,
                    verifier: verifier_files,
                    verifier_only,
                    gates,
                },
                "{drafter:?} against {verifier:?}"
            );
        }
    }
}
