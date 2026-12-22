//! What the implementer does after a review or a discussion. The reviewer model never chooses it.

use serde::{Deserialize, Serialize};

use crate::context::clip_middle;
use crate::history::{SettledReview, disputed_before, open_findings, turns_of};
use crate::store::{
    DiscussionActor, DiscussionTurnRecord, FindingCategory, FindingDisposition, LoopHistory,
    ReviewScope, ReviewVerdict, SpentReviews,
};

/// A dispute repeats texts that the result or the history has in full.
const MAX_REASON_BYTES: usize = 4_000;
const MAX_ALL_REASON_BYTES: usize = 8_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NextStep {
    Stop,
    AskUser,
    HandBack,
    ReReview,
    Respond,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopDecision {
    pub next: NextStep,
    pub reason: String,
    pub round: u32,
    pub max_rounds: u32,
    /// Round numbers also count failed jobs and approving reviews after an approval, so this does not
    /// follow from `round`.
    pub rounds_left: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_fix: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ci_fixes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rebases: Option<u32>,
    /// Findings that need a coordinator's decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub divergence: Vec<String>,
    /// Findings that the reviewer maintained and that may be discussed again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maintained: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repeated_disputes: Vec<RepeatedDispute>,
}

/// A finding on which the implementer and the reviewer still disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatedDispute {
    pub finding: String,
    /// The disputed finding that `finding` raises again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    pub implementer_reason: String,
    pub reviewer_reason: String,
}

impl LoopDecision {
    fn new(round: u32, spent: SpentReviews, max_rounds: u32) -> Self {
        let budget = |count, scope: ReviewScope| {
            let limit = scope.after_approval_limit();
            if count > 0 {
                (Some(count), limit)
            } else {
                (None, None)
            }
        };
        let (ci_fix, max_ci_fixes) = budget(spent.ci_fixes, ReviewScope::CiFix);
        let (rebase, max_rebases) = budget(spent.rebases, ReviewScope::Rebase);
        Self {
            next: NextStep::Stop,
            reason: String::new(),
            round,
            max_rounds,
            rounds_left: max_rounds.saturating_sub(spent.rounds),
            ci_fix,
            max_ci_fixes,
            rebase,
            max_rebases,
            divergence: Vec::new(),
            maintained: Vec::new(),
            repeated_disputes: Vec::new(),
        }
    }

    fn then(self, next: NextStep, reason: impl Into<String>) -> Self {
        Self {
            next,
            reason: reason.into(),
            ..self
        }
    }

    fn diverges(self, divergence: Vec<String>) -> Self {
        let reason = "a divergence from the filed intent needs a coordinator decision";
        Self { divergence, ..self }.then(NextStep::HandBack, reason)
    }

    fn disputes(self, mut disputes: Vec<RepeatedDispute>, reason: &str) -> Self {
        let limit = MAX_REASON_BYTES.min(MAX_ALL_REASON_BYTES / (2 * disputes.len()));
        for dispute in &mut disputes {
            for text in [
                &mut dispute.implementer_reason,
                &mut dispute.reviewer_reason,
            ] {
                *text = clip_middle(text, limit).into_owned();
            }
        }
        Self {
            repeated_disputes: disputes,
            ..self
        }
        .then(NextStep::AskUser, reason)
    }

    fn findings_remain(self) -> Self {
        if self.rounds_left == 0 {
            let reason = format!(
                "findings remain, and the loop's {} rounds are spent",
                self.max_rounds
            );
            self.then(NextStep::HandBack, reason)
        } else {
            self.then(NextStep::ReReview, "findings remain")
        }
    }
}

/// Decides after a review that `history` does not hold yet.
pub fn after_review(
    history: &LoopHistory,
    scope: ReviewScope,
    round: u32,
    settled: &SettledReview,
    max_rounds: u32,
) -> LoopDecision {
    let approves = settled.verdict == ReviewVerdict::Approve;
    let spent = history.spent.with(scope, approves);
    let decision = LoopDecision::new(round, spent, max_rounds);
    if approves {
        return decision.then(NextStep::Stop, "the review approves the PR");
    }
    let divergence: Vec<_> = settled
        .findings
        .iter()
        .filter(|f| f.category == FindingCategory::Divergence)
        .map(|f| f.id.clone())
        .collect();
    if !divergence.is_empty() {
        return decision.diverges(divergence);
    }
    let disputes: Vec<_> = settled
        .raised_findings()
        .iter()
        .filter_map(|finding| {
            let previous = finding.previous.as_deref()?;
            let reason = disputed_before(&history.rounds, previous)?;
            Some(RepeatedDispute {
                finding: finding.id.clone(),
                previous: Some(previous.to_owned()),
                implementer_reason: reason.to_owned(),
                reviewer_reason: finding.body.clone(),
            })
        })
        .collect();
    if !disputes.is_empty() {
        return decision.disputes(disputes, "the reviewer raised a disputed finding again");
    }
    decision.findings_remain()
}

/// Where the talk about an open finding stands.
enum Standing {
    /// The reviewer had the last word and kept the finding.
    Maintained,
    /// The same, or the implementer disagrees again, and no exchange is left.
    Exhausted,
    /// The implementer disputed, deferred or replied to it, and the reviewer has not answered.
    AwaitsReviewer,
    /// It needs a fix, or the implementer's first answer.
    AwaitsChange,
}

fn standing(turns: &[&DiscussionTurnRecord], max_exchanges: u32) -> Standing {
    let Some(last) = turns.last() else {
        return Standing::AwaitsChange;
    };
    let by_reviewer = last.actor == DiscussionActor::Reviewer;
    let disagrees = by_reviewer
        || matches!(
            last.disposition,
            None | Some(FindingDisposition::Discuss | FindingDisposition::Maintained)
        );
    let exchanges = turns
        .iter()
        .filter(|turn| turn.actor == DiscussionActor::Reviewer)
        .count();
    match (disagrees, by_reviewer) {
        (false, _) => Standing::AwaitsChange,
        _ if exchanges >= max_exchanges as usize => Standing::Exhausted,
        (_, true) => Standing::Maintained,
        (_, false) => Standing::AwaitsReviewer,
    }
}

/// Decides after a discussion whose exchange `history` holds. `Stop` asks the caller to
/// approve the PR.
pub fn after_discussion(
    history: &LoopHistory,
    round: u32,
    max_rounds: u32,
    max_exchanges: u32,
) -> LoopDecision {
    let decision = LoopDecision::new(round, history.spent, max_rounds);
    let open: Vec<_> = open_findings(&history.rounds)
        .into_iter()
        .filter(|o| o.round == round || o.finding.severity.requests_changes())
        .collect();
    if open.is_empty() {
        return decision.then(
            NextStep::Stop,
            "every finding of the loop is settled, so the discussion approves the PR",
        );
    }
    let divergence: Vec<_> = open
        .iter()
        .filter(|o| o.finding.category == FindingCategory::Divergence)
        .map(|o| o.finding.id.clone())
        .collect();
    if !divergence.is_empty() {
        return decision.diverges(divergence);
    }
    let (mut disputes, mut maintained, mut awaits_reviewer) = (Vec::new(), Vec::new(), false);
    let latest = history.rounds.iter().rfind(|r| r.record.round == round);
    for finding in open.iter().filter(|o| o.round == round).map(|o| o.finding) {
        let turns: Vec<_> = latest
            .into_iter()
            .flat_map(|r| turns_of(r, finding))
            .collect();
        match standing(&turns, max_exchanges) {
            Standing::Exhausted => {
                let last_word = |actor| {
                    let turn = turns.iter().rfind(|turn| turn.actor == actor);
                    turn.map(|turn| turn.body.clone()).unwrap_or_default()
                };
                disputes.push(RepeatedDispute {
                    finding: finding.id.clone(),
                    previous: None,
                    implementer_reason: last_word(DiscussionActor::Implementer),
                    reviewer_reason: last_word(DiscussionActor::Reviewer),
                });
            }
            Standing::Maintained => maintained.push(finding.id.clone()),
            Standing::AwaitsReviewer => awaits_reviewer = true,
            Standing::AwaitsChange => {}
        }
    }
    if !disputes.is_empty() {
        let reason =
            format!("the reviewer maintained a finding after {max_exchanges} discussion exchanges");
        return decision.disputes(disputes, &reason);
    }
    if !maintained.is_empty() {
        let reason = "the reviewer maintained a finding; fix it or answer with new evidence";
        return LoopDecision {
            maintained,
            ..decision
        }
        .then(NextStep::Respond, reason);
    }
    if awaits_reviewer {
        let reason = "another disputed or deferred finding is not discussed yet";
        return decision.then(NextStep::Respond, reason);
    }
    decision.findings_remain()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::settle_review;
    use crate::history::tests::{finding, round, turn};
    use crate::store::{FindingSeverity, LoopRound, ReviewFinding};

    use DiscussionActor::{Implementer, Reviewer};
    use FindingDisposition::{Discuss, Fix, Maintained, Resolved, Withdrawn};
    use FindingSeverity::{High, Low};
    use NextStep::{AskUser, HandBack, ReReview, Respond, Stop};
    use ReviewScope::{CiFix, Full};

    fn divergence(id: &str) -> ReviewFinding {
        ReviewFinding {
            category: FindingCategory::Divergence,
            ..finding(id, High, None)
        }
    }

    fn refused(
        number: u32,
        findings: Vec<ReviewFinding>,
        turns: Vec<DiscussionTurnRecord>,
    ) -> LoopRound {
        round(number, ReviewVerdict::RequestChanges, findings, turns)
    }

    /// The IDs that a decision names, whatever it names them for.
    fn named(decision: &LoopDecision) -> Vec<&str> {
        let disputes = decision.repeated_disputes.iter().map(|d| &d.finding);
        let ids = decision.divergence.iter().chain(&decision.maintained);
        ids.chain(disputes).map(String::as_str).collect()
    }

    #[test]
    fn a_review_decides_by_its_verdict_then_divergences_disputes_and_the_cap() {
        let first = |turns| vec![refused(1, vec![finding("1.1", High, None)], turns)];
        let disputed = || vec![turn("1.1", Implementer, Discuss, "by design")];
        let again = || vec![finding("", High, Some("1.1"))];
        let carried = |id| {
            let dispute = vec![turn(id, Implementer, Discuss, "by design")];
            let mut rounds = vec![refused(1, vec![finding(id, High, None)], dispute)];
            let answer = settle_review(2, vec![], vec![], &open_findings(&rounds));
            assert_eq!(answer.ignored, 1);
            rounds.push(refused(2, answer.findings, vec![]));
            rounds
        };
        for (name, rounds, scope, spent, findings, next, ids) in [
            ("approval at the cap", vec![], Full, 2, vec![], Stop, vec![]),
            (
                "advice at the cap",
                vec![],
                Full,
                2,
                vec![finding("", Low, None)],
                HandBack,
                vec![],
            ),
            (
                "advice",
                vec![],
                Full,
                0,
                vec![finding("", Low, None)],
                ReReview,
                vec![],
            ),
            (
                "last round",
                vec![],
                Full,
                2,
                vec![finding("", High, None)],
                HandBack,
                vec![],
            ),
            (
                "divergence before a dispute",
                first(disputed()),
                Full,
                1,
                vec![finding("", High, Some("1.1")), divergence("")],
                HandBack,
                vec!["9.2"],
            ),
            (
                "dispute raised again, at the cap",
                first(disputed()),
                Full,
                2,
                again(),
                AskUser,
                vec!["9.1"],
            ),
            (
                "dispute that was discussed",
                first(vec![
                    turn("1.1", Implementer, Discuss, "by design"),
                    DiscussionTurnRecord {
                        disposition: None,
                        ..turn("1.1", Implementer, Discuss, "see the docs")
                    },
                    turn("1.1", Reviewer, Maintained, "no"),
                ]),
                Full,
                1,
                again(),
                AskUser,
                vec!["9.1"],
            ),
            (
                "dispute given up for a fix",
                first(vec![
                    turn("1.1", Implementer, Discuss, "by design"),
                    turn("1.1", Implementer, Resolved, "fixed"),
                ]),
                Full,
                1,
                again(),
                ReReview,
                vec![],
            ),
            (
                "dispute that the model ignored",
                first(disputed()),
                Full,
                1,
                vec![],
                ReReview,
                vec![],
            ),
            (
                "ignored dispute raised again",
                carried("1.1"),
                Full,
                1,
                vec![finding("", High, Some("2.1"))],
                AskUser,
                vec!["9.1"],
            ),
            (
                "ignored dispute with a colliding ID raised again",
                carried("2.1"),
                Full,
                1,
                vec![finding("", High, Some("2/2.1"))],
                AskUser,
                vec!["9.1"],
            ),
            (
                "CI fix with findings",
                vec![round(1, ReviewVerdict::Approve, vec![], vec![])],
                CiFix,
                1,
                vec![finding("", High, None)],
                ReReview,
                vec![],
            ),
        ] {
            let history = LoopHistory {
                spent: SpentReviews {
                    rounds: spent,
                    ..SpentReviews::default()
                },
                rounds,
                latest_is_lost: false,
                stale_review: None,
            };
            let open = open_findings(&history.rounds);
            let settled = settle_review(9, findings, vec![], &open);
            let got = after_review(&history, scope, 9, &settled, 3);
            assert_eq!((got.next, named(&got)), (next, ids), "{name}");
            let free = scope == CiFix && settled.verdict == ReviewVerdict::Approve;
            assert_eq!(got.rounds_left, 3 - spent - u32::from(!free), "{name}");
            let ci = (scope == CiFix).then_some((1, 2));
            assert_eq!(got.ci_fix.zip(got.max_ci_fixes), ci, "{name}");
            for dispute in &got.repeated_disputes {
                assert!(!dispute.implementer_reason.is_empty(), "{name}");
                assert!(dispute.reviewer_reason.starts_with("body"), "{name}");
            }
        }
    }

    #[test]
    fn a_discussion_decides_by_what_is_left_open_in_the_loop() {
        let both = |turns| {
            let findings = ["1.1", "1.2"].map(|id| finding(id, High, None));
            vec![refused(1, findings.into(), turns)]
        };
        let closed = |id| turn(id, Reviewer, Withdrawn, "right");
        let kept = |id| turn(id, Reviewer, Maintained, "still wrong");
        let says = |id, disposition| turn(id, Implementer, disposition, "my view");
        let skipped = |severity| {
            vec![
                refused(1, vec![finding("1.1", severity, None)], vec![]),
                refused(2, vec![finding("2.1", High, None)], vec![closed("2.1")]),
            ]
        };
        for (name, rounds, spent, next, ids) in [
            (
                "all settled, at the cap",
                both(vec![closed("1.1"), closed("1.2")]),
                3,
                Stop,
                vec![],
            ),
            (
                "an older low finding was left out",
                skipped(Low),
                2,
                Stop,
                vec![],
            ),
            (
                "an older high finding was left out",
                skipped(High),
                2,
                ReReview,
                vec![],
            ),
            (
                "divergence",
                vec![refused(
                    1,
                    vec![finding("1.1", High, None), divergence("1.2")],
                    vec![kept("1.1")],
                )],
                1,
                HandBack,
                vec!["1.2"],
            ),
            (
                "maintained",
                both(vec![kept("1.1"), closed("1.2")]),
                3,
                Respond,
                vec!["1.1"],
            ),
            (
                "maintained at the exchange cap",
                both(vec![kept("1.1"), kept("1.1"), kept("1.2")]),
                1,
                AskUser,
                vec!["1.1"],
            ),
            (
                "disputed again past the exchange cap",
                both(vec![
                    kept("1.1"),
                    kept("1.1"),
                    says("1.1", Discuss),
                    closed("1.2"),
                ]),
                1,
                AskUser,
                vec!["1.1"],
            ),
            (
                "fix promised at the exchange cap",
                both(vec![
                    kept("1.1"),
                    kept("1.1"),
                    says("1.1", Fix),
                    closed("1.2"),
                ]),
                1,
                ReReview,
                vec![],
            ),
            (
                "another dispute is not discussed",
                both(vec![closed("1.1"), says("1.2", Discuss)]),
                3,
                Respond,
                vec![],
            ),
            (
                "another finding is deferred",
                both(vec![closed("1.1"), says("1.2", Maintained)]),
                1,
                Respond,
                vec![],
            ),
            (
                "the other finding is fixed",
                both(vec![closed("1.1"), says("1.2", Resolved)]),
                1,
                ReReview,
                vec![],
            ),
            (
                "the fix has no round left",
                both(vec![closed("1.1"), says("1.2", Resolved)]),
                3,
                HandBack,
                vec![],
            ),
        ] {
            let number = rounds.last().unwrap().record.round;
            let history = LoopHistory {
                spent: SpentReviews {
                    rounds: spent,
                    ..SpentReviews::default()
                },
                rounds,
                latest_is_lost: false,
                stale_review: None,
            };
            let got = after_discussion(&history, number, 3, 2);
            assert_eq!((got.next, named(&got)), (next, ids), "{name}");
            assert_eq!(got.rounds_left, 3 - spent, "{name}");
        }
    }
}
