use std::collections::BTreeSet;

use foreman_contract::body::{
    AbsentSection, ForemanBlockProblem, ForemanBlockRead, ForemanLane, heading_matches, headings,
    normalize_lines, read_draft_foreman_block, valid_foreman_block,
};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{
    RefineAction, RefineBriefAction, RefineBriefPayload, RefineDisposition, RefineResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::lanes::gate_status;
use super::{Admitted, Engine, Pass, Start, log_declined};
use crate::error::{CoordError, CoordResult};
use crate::gates::{ChangeGate, GateHits, touched_file};
use crate::judge::{
    Finding, JudgeRole, Verdict, Verification, is_unchanged, parse_draft, parse_verification,
};
use crate::notify::AlertStatus;
use crate::state::{VerifiedDraft, Work, WorkState};

const MAX_DRAFTS: usize = 2;

/// Rules of `foremand` that the drafter can satisfy without a decision.
const MECHANICAL_RULES: [&str; 18] = [
    "refinement-path",
    "evidence-plan",
    "bug-evidence-plan",
    "intermittent-evidence",
    "scope-fanout",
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
        "missing existing choice: \"",
    ],
};

const DEFERRED_REASONS: Messages = Messages {
    exact: &["default branch SHA unavailable"],
    parameterized: &["stale issue body: expected revision "],
};

const ACTIVE_VERSION: u32 = 1;

/// Payload of active work. Empty in rows of earlier releases.
#[derive(Serialize, Deserialize)]
struct ActiveWork {
    v: u32,
    lint_repairs: u32,
}

fn active_work(issue: u64, key: &str, lint_repairs: u32) -> Work {
    let active = ActiveWork {
        v: ACTIVE_VERSION,
        lint_repairs,
    };
    Work {
        key: key.to_owned(),
        issue,
        state: WorkState::Active,
        payload: json!(active).to_string(),
    }
}

/// The repairs that the work spent. An unreadable payload counts as `cap`, so it renews nothing.
fn spent_repairs(work: Option<&Work>, cap: u32) -> u32 {
    let Some(work) = work.filter(|work| !work.payload.is_empty()) else {
        return 0;
    };
    serde_json::from_str::<ActiveWork>(&work.payload)
        .ok()
        .filter(|active| active.v == ACTIVE_VERSION)
        .map_or(cap, |active| active.lint_repairs)
}

#[derive(Debug, Clone, Copy, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum HoldReason {
    FounderQuestions,
    InvestigationQuestions,
    GatedTouches,
    PreviewRefused,
    LintRepairsExhausted,
    RevisionsExhausted,
}

enum Outcome {
    Verified(VerifiedDraft),
    Held(AlertStatus),
    /// A budget refused the next wake or the facts moved. The work stays open.
    Open,
}

enum Review {
    Accepted(VerifiedDraft),
    Held(AlertStatus, HoldReason),
    /// Costs a lint repair.
    Malformed(Vec<Finding>),
    /// Costs a draft round. Holds for the reason if none is left.
    Rejected(Vec<Finding>, HoldReason),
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
    /// A founder call, or text that is not known to be anything else.
    Founder,
}

impl DraftQuestions {
    fn read(markdown: &str) -> Self {
        let lines = normalize_lines(markdown);
        let mut sections = headings(markdown);
        sections.retain(|heading| heading.level <= 2);
        let mut questions = Vec::new();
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
            for line in content.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let Some(question) = investigation(line) else {
                    return Self::Founder;
                };
                questions.push(question.to_owned());
            }
        }
        if questions.is_empty() {
            Self::None
        } else {
            Self::Investigation(questions)
        }
    }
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

fn investigation(line: &str) -> Option<&str> {
    let text = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim_start();
    let (prefix, question) = text.split_once(':')?;
    let is_investigation = prefix.eq_ignore_ascii_case("Investigation");
    let is_question = !question.trim().is_empty() && !names_founder(question);
    (is_investigation && is_question).then(|| question.trim())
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
    brief: Value,
    commit: String,
}

impl Subject<'_> {
    fn context(&self) -> Value {
        let issue = &self.issue.live.issue;
        json!({
            "repo": self.pass.snapshot.repo.repo,
            "main": self.commit,
            "issue": {
                "number": issue.number,
                "title": issue.title,
                "labels": issue.labels,
                "body": issue.body,
            },
            "brief": self.brief,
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

fn log_verification(
    subject: &Subject<'_>,
    (draft_round, lint_repairs_used): (usize, u32),
    drafter: &[String],
    verification: &Verification,
) {
    let touches = TouchAttribution::new(&subject.pass.gate, drafter, &verification.touches);
    tracing::info!(
        target: "foreman_coordinatord::refine",
        issue = subject.issue.number(),
        draft_round,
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
        lint_repairs_used,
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

fn draft_lane(markdown: &str) -> Result<ForemanLane, String> {
    match read_draft_foreman_block(markdown) {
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

fn hold_draft(
    subject: &Subject<'_>,
    status: AlertStatus,
    reason: HoldReason,
    (draft_round, lint_repairs_used): (usize, u32),
) -> Outcome {
    tracing::info!(
        target: "foreman_coordinatord::refine",
        issue = subject.issue.number(),
        draft_round,
        lint_repairs_used,
        hold_reason = <&str>::from(reason),
        "held a draft"
    );
    Outcome::Held(status)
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
            let Some(issue) = self.admitted(entry.issue).await? else {
                continue;
            };
            if entry.disposition == RefineDisposition::Refresh {
                self.refresh(pass, &issue).await?;
            } else {
                Box::pin(self.refine(pass, &issue)).await?;
            }
        }
        Ok(())
    }

    async fn refresh(&self, pass: &Pass, issue: &Admitted) -> CoordResult<()> {
        let lane = valid_foreman_block(&issue.live.issue.body).and_then(|block| block.lane);
        let touches = lane.iter().flat_map(|lane| &lane.touches);
        if let Some(status) = gate_status(pass.gate.check(touches.map(String::as_str))) {
            return self.hold(issue, "refine", status).await;
        }
        if !self.episode_is_active(issue).await? {
            return self
                .hold(issue, "episode", AlertStatus::NeedsDecision)
                .await;
        }
        let refresh = self
            .services
            .refine_refresh(issue.number(), &issue.live.revision);
        let result = self.admit_action(Start::New, refresh).await?;
        tracing::info!(issue = issue.number(), action = ?result.action, "refreshed the issue");
        Ok(())
    }

    async fn refine(&self, pass: &Pass, issue: &Admitted) -> CoordResult<()> {
        let key = format!("refine:{}:{}", issue.number(), issue.live.revision);
        let known = self.state.work(&key).await?;
        let draft = match known.as_ref().map(|work| work.state) {
            Some(WorkState::Done | WorkState::Failed) => return Ok(()),
            Some(WorkState::Verified) => known.as_ref().and_then(stored_draft),
            Some(WorkState::Active) | None => None,
        };
        let draft = match draft {
            Some(draft) => draft,
            None => {
                let cap = self.config.budgets.max_lint_repairs;
                let work = (key.as_str(), spent_repairs(known.as_ref(), cap));
                match Box::pin(self.prepare(pass, issue, work)).await? {
                    Some(draft) => draft,
                    None => return Ok(()),
                }
            }
        };
        self.apply(issue, &key, &draft).await
    }

    async fn settle(
        &self,
        issue: &Admitted,
        key: &str,
        (state, payload): (WorkState, String),
        status: Option<AlertStatus>,
    ) -> CoordResult<()> {
        let work = Work {
            key: key.to_owned(),
            issue: issue.number(),
            state,
            payload,
        };
        let source = format!("refine:{}", issue.number());
        let alert = status.map(|status| issue.alert(status, source, &issue.live.revision));
        self.state.settle_work(work, alert, self.now()).await?;
        Ok(())
    }

    async fn prepare(
        &self,
        pass: &Pass,
        issue: &Admitted,
        (key, lint_repairs): (&str, u32),
    ) -> CoordResult<Option<VerifiedDraft>> {
        if !self.episode_is_active(issue).await? {
            self.hold(issue, "episode", AlertStatus::NeedsDecision)
                .await?;
            return Ok(None);
        }
        let answer = self.services.refine_brief(issue.number()).await?;
        let Some(brief) = answer
            .brief
            .filter(|_| answer.action == RefineBriefAction::Brief)
        else {
            log_declined(issue.number(), "brief", &answer.reasons.join("; "));
            return Ok(None);
        };
        let subject = subject(pass, issue, brief)?;
        let failed = (WorkState::Failed, String::new());
        match Box::pin(self.draft_and_verify(&subject, (key, lint_repairs))).await {
            Ok(Outcome::Verified(draft)) => {
                let payload = serde_json::to_string(&draft)
                    .map_err(|error| CoordError::answer("judge", error))?;
                self.settle(issue, key, (WorkState::Verified, payload), None)
                    .await?;
                Ok(Some(draft))
            }
            Ok(Outcome::Held(status)) => {
                self.settle(issue, key, failed, Some(status)).await?;
                Ok(None)
            }
            Ok(Outcome::Open) => Ok(None),
            Err(CoordError::Judge(error)) if error.settles_work() => {
                log_declined(issue.number(), "refinement", &error);
                let status = Some(AlertStatus::NeedsDecision);
                self.settle(issue, key, failed, status).await?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn draft_and_verify(
        &self,
        subject: &Subject<'_>,
        (key, mut lint_repairs): (&str, u32),
    ) -> CoordResult<Outcome> {
        let mut correction = Value::Null;
        let mut draft_round = 1;
        loop {
            let mut context = subject.context();
            if !correction.is_null() {
                context["correction"] = correction;
            }
            let work = Some(active_work(subject.issue.number(), key, lint_repairs));
            let question = (JudgeRole::Drafter, context);
            let Some(answer) = self.ask_about(subject, question, work).await? else {
                return Ok(Outcome::Open);
            };
            let markdown = parse_draft(answer)?;
            let spent = (draft_round, lint_repairs);
            let held = |status, reason| Ok(hold_draft(subject, status, reason, spent));
            let findings = match Box::pin(self.review(subject, &markdown, spent)).await? {
                Review::Accepted(draft) => return Ok(Outcome::Verified(draft)),
                Review::Open => return Ok(Outcome::Open),
                Review::Held(status, reason) => return held(status, reason),
                Review::Malformed(findings) => {
                    if lint_repairs >= self.config.budgets.max_lint_repairs {
                        let reason = HoldReason::LintRepairsExhausted;
                        return held(AlertStatus::NeedsDecision, reason);
                    }
                    lint_repairs += 1;
                    findings
                }
                Review::Rejected(findings, reason) => {
                    if draft_round >= MAX_DRAFTS {
                        return held(AlertStatus::NeedsDecision, reason);
                    }
                    draft_round += 1;
                    findings
                }
            };
            correction = json!({ "draft_markdown": markdown, "findings": findings });
        }
    }

    async fn ask_about(
        &self,
        subject: &Subject<'_>,
        question: (JudgeRole, Value),
        work: Option<Work>,
    ) -> CoordResult<Option<Value>> {
        let checkout = (subject.commit.as_str(), &subject.pass.source);
        self.ask(subject.issue, question, work, checkout).await
    }

    async fn review(
        &self,
        subject: &Subject<'_>,
        markdown: &str,
        spent: (usize, u32),
    ) -> CoordResult<Review> {
        let lane = draft_lane(markdown);
        if let Ok(lane) = &lane {
            let hit = subject
                .pass
                .gate
                .check(lane.touches.iter().map(String::as_str));
            if let Some(status) = gate_status(hit) {
                return Ok(Review::Held(status, HoldReason::GatedTouches));
            }
        }
        match DraftQuestions::read(markdown) {
            DraftQuestions::None => {}
            DraftQuestions::Founder => {
                return Ok(Review::Held(
                    AlertStatus::NeedsDecision,
                    HoldReason::FounderQuestions,
                ));
            }
            DraftQuestions::Investigation(questions) => {
                return Ok(Review::Rejected(
                    investigate(questions).collect(),
                    HoldReason::InvestigationQuestions,
                ));
            }
        }
        let lane = match lane {
            Ok(lane) => lane,
            Err(problem) => {
                let correction = "Correct the `## Foreman` block as `brief.template` shows.";
                return Ok(Review::Malformed(vec![finding(problem, correction)]));
            }
        };
        if let Some(refused) = self.preview(subject, markdown).await? {
            return Ok(refused);
        }
        self.verify(subject, markdown, &lane, spent).await
    }

    async fn preview(&self, subject: &Subject<'_>, markdown: &str) -> CoordResult<Option<Review>> {
        let number = subject.issue.number();
        let revision = &subject.issue.live.revision;
        let result = self
            .services
            .refine_preview(number, markdown, revision)
            .await?;
        if result.action == RefineAction::Applied {
            return Ok(None);
        }
        let findings = refusals(&result);
        let messages: Vec<_> = findings.iter().map(|f| f.evidence.as_str()).collect();
        log_declined(number, "preview", &messages.join("; "));
        let held = |status| Review::Held(status, HoldReason::PreviewRefused);
        Ok(Some(match Refusal::of(&result) {
            Refusal::Repair => Review::Malformed(findings),
            Refusal::Defer => Review::Open,
            Refusal::Hold => held(AlertStatus::NeedsDecision),
            Refusal::HoldForUi => held(AlertStatus::UiQaRequired),
        }))
    }

    async fn verify(
        &self,
        subject: &Subject<'_>,
        markdown: &str,
        lane: &ForemanLane,
        spent: (usize, u32),
    ) -> CoordResult<Review> {
        let sha256 = sha256_hex(markdown.as_bytes());
        let mut context = subject.context();
        context["draft_markdown"] = json!(markdown);
        let Some(answer) = self
            .ask_about(subject, (JudgeRole::Verifier, context), None)
            .await?
        else {
            return Ok(Review::Open);
        };
        let verification = parse_verification(answer)?;
        log_verification(subject, spent, &lane.touches, &verification);
        let touches = lane.touches.iter().chain(&verification.touches);
        let hit = subject.pass.gate.check(touches.map(String::as_str));
        if let Some(status) = gate_status(hit) {
            return Ok(Review::Held(status, HoldReason::GatedTouches));
        }
        let asks_founder = verification.questions.iter().any(|q| names_founder(q));
        if verification.founder_questions || asks_founder {
            let reason = HoldReason::FounderQuestions;
            return Ok(Review::Held(AlertStatus::NeedsDecision, reason));
        }
        let mut findings = verification.findings;
        if verification.investigation_questions {
            findings.extend(investigate(verification.questions));
            let reason = HoldReason::InvestigationQuestions;
            return Ok(Review::Rejected(findings, reason));
        }
        if verification.verdict == Verdict::Revise {
            return Ok(Review::Rejected(findings, HoldReason::RevisionsExhausted));
        }
        Ok(Review::Accepted(VerifiedDraft {
            markdown: markdown.to_owned(),
            sha256,
            revision: subject.issue.live.revision.clone(),
        }))
    }

    async fn apply(&self, issue: &Admitted, key: &str, draft: &VerifiedDraft) -> CoordResult<()> {
        let current = self.github.issue(issue.number()).await?;
        let intact = is_unchanged(&draft.markdown, &draft.sha256)
            && current.open
            && current.revision == draft.revision
            && self.goal.admit(&current.issue).is_ok();
        let refusal = if !intact {
            "the draft or the issue changed".to_owned()
        } else if !self.episode_is_active(issue).await? {
            log_declined(issue.number(), "apply", &"the episode is not active");
            return self
                .hold(issue, "episode", AlertStatus::NeedsDecision)
                .await;
        } else {
            let action = self.services.refine_apply(issue.number(), draft);
            match self.admit_action(Start::New, action).await {
                Ok(result) if result.action == RefineAction::Applied => {
                    let done = (WorkState::Done, String::new());
                    return self.settle(issue, key, done, None).await;
                }
                Ok(result) => result.reasons.join("; "),
                Err(error) if error.is_refusal() => error.to_string(),
                Err(error) => return Err(error),
            }
        };
        log_declined(issue.number(), "apply", &refusal);
        let failed = (WorkState::Failed, String::new());
        self.settle(issue, key, failed, Some(AlertStatus::NeedsDecision))
            .await
    }
}

fn subject<'a>(
    pass: &'a Pass,
    issue: &'a Admitted,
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
        brief,
        commit,
    })
}

fn stored_draft(work: &Work) -> Option<VerifiedDraft> {
    serde_json::from_str(&work.payload).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use foreman_contract::config::parse_config;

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
