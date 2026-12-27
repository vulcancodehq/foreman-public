use std::collections::BTreeSet;

use foreman_contract::body::{
    AbsentSection, ForemanBlockProblem, ForemanBlockRead, ForemanLane, read_draft_foreman_block,
    valid_foreman_block,
};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{
    RefineAction, RefineBriefAction, RefineBriefPayload, RefineDisposition, RefineResult,
};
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

enum Outcome {
    Verified(VerifiedDraft),
    Held(AlertStatus),
    /// A budget refused the next wake. The work stays open.
    OutOfBudget,
}

enum Review {
    Accepted(VerifiedDraft),
    Held(AlertStatus),
    Rejected(Vec<Finding>),
    OutOfBudget,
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
    draft_round: usize,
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
        open_questions = verification.open_questions,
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

fn refusals(result: RefineResult) -> Vec<Finding> {
    let gaps = result.gaps.into_iter().map(|gap| gap.message);
    let reasons = result.reasons.into_iter().chain(result.findings);
    reasons
        .chain(gaps)
        .map(|message| finding(message, "Resolve this refusal of the preview."))
        .collect()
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
            Some(WorkState::Verified) => known.and_then(|work| stored_draft(&work)),
            Some(WorkState::Active) | None => None,
        };
        let draft = match draft {
            Some(draft) => draft,
            None => match Box::pin(self.prepare(pass, issue, &key)).await? {
                Some(draft) => draft,
                None => return Ok(()),
            },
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
        key: &str,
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
        self.settle(issue, key, (WorkState::Active, String::new()), None)
            .await?;
        let failed = (WorkState::Failed, String::new());
        match Box::pin(self.draft_and_verify(&subject)).await {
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
            Ok(Outcome::OutOfBudget) => Ok(None),
            Err(CoordError::Judge(error)) if error.settles_work() => {
                log_declined(issue.number(), "refinement", &error);
                let status = Some(AlertStatus::NeedsDecision);
                self.settle(issue, key, failed, status).await?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn draft_and_verify(&self, subject: &Subject<'_>) -> CoordResult<Outcome> {
        let mut correction = Value::Null;
        for draft_round in 1..=MAX_DRAFTS {
            let mut context = subject.context();
            if !correction.is_null() {
                context["correction"] = correction;
            }
            let Some(answer) = self.ask_about(subject, JudgeRole::Drafter, context).await? else {
                return Ok(Outcome::OutOfBudget);
            };
            let markdown = parse_draft(answer)?;
            match Box::pin(self.review(subject, &markdown, draft_round)).await? {
                Review::Accepted(draft) => return Ok(Outcome::Verified(draft)),
                Review::Held(status) => return Ok(Outcome::Held(status)),
                Review::OutOfBudget => return Ok(Outcome::OutOfBudget),
                Review::Rejected(findings) => {
                    correction = json!({ "draft_markdown": markdown, "findings": findings });
                }
            }
        }
        Ok(Outcome::Held(AlertStatus::NeedsDecision))
    }

    async fn ask_about(
        &self,
        subject: &Subject<'_>,
        role: JudgeRole,
        context: Value,
    ) -> CoordResult<Option<Value>> {
        let checkout = (subject.commit.as_str(), &subject.pass.source);
        self.ask(subject.issue, (role, context), checkout).await
    }

    async fn review(
        &self,
        subject: &Subject<'_>,
        markdown: &str,
        draft_round: usize,
    ) -> CoordResult<Review> {
        let lane = match draft_lane(markdown) {
            Ok(lane) => lane,
            Err(problem) => {
                let correction = "Correct the `## Foreman` block as `brief.template` shows.";
                return Ok(Review::Rejected(vec![finding(problem, correction)]));
            }
        };
        let sha256 = sha256_hex(markdown.as_bytes());
        let mut context = subject.context();
        context["draft_markdown"] = json!(markdown);
        let Some(answer) = self
            .ask_about(subject, JudgeRole::Verifier, context)
            .await?
        else {
            return Ok(Review::OutOfBudget);
        };
        let verification = parse_verification(answer)?;
        log_verification(subject, draft_round, &lane.touches, &verification);
        let touches = lane.touches.iter().chain(&verification.touches);
        let hit = subject.pass.gate.check(touches.map(String::as_str));
        if let Some(status) = gate_status(hit) {
            return Ok(Review::Held(status));
        }
        if verification.verdict == Verdict::Revise {
            return Ok(Review::Rejected(verification.findings));
        }
        if verification.open_questions {
            return Ok(Review::Held(AlertStatus::NeedsDecision));
        }
        let draft = VerifiedDraft {
            markdown: markdown.to_owned(),
            sha256,
            revision: subject.issue.live.revision.clone(),
        };
        if !is_unchanged(&draft.markdown, &draft.sha256) {
            return Ok(Review::Held(AlertStatus::NeedsDecision));
        }
        let preview = self
            .services
            .refine_apply(subject.issue.number(), &draft, true)
            .await?;
        Ok(if preview.action == RefineAction::Applied {
            Review::Accepted(draft)
        } else {
            Review::Rejected(refusals(preview))
        })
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
            let action = self.services.refine_apply(issue.number(), draft, false);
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
