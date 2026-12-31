//! What the implementer does after a review or a discussion. The reviewer model never chooses it.

use std::collections::BTreeSet;

use foreman_protocol::events::{DiffGrowth, OscillationWarning, RecurrenceGranularity};
use serde::{Deserialize, Serialize};

use crate::context::clip_middle;
use crate::history::{
    MIN_BLOAT_ROUNDS, SettledReview, disputed_before, initial_lines, normalized_path,
    open_findings, recurring_findings, reviews_whole_pr, turns_of, whole_pr_rounds,
};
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

/// What a loop with open findings ran into, besides any spent rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopStopCause {
    Oscillation,
    Bloat,
}

/// `None` turns a hand-back off.
#[derive(Debug, Clone, Copy)]
pub struct LoopLimits {
    pub max_rounds: u32,
    pub oscillation_heads: Option<u32>,
    pub bloat_lines: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopDecision {
    pub next: NextStep,
    pub reason: String,
    /// Set only on a `HandBack` for remaining findings, also when the rounds are spent. It stays
    /// when the size limit drops `oscillation_warning` and `diff_growth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_cause: Option<LoopStopCause>,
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
    /// Advice only, unless `stop_cause` is `Oscillation`. It never changes the verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oscillation_warning: Option<OscillationWarning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_growth: Option<DiffGrowth>,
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
            stop_cause: None,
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
            oscillation_warning: None,
            diff_growth: None,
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

    fn stops_spiralling(self, limits: LoopLimits, whole_rounds: u32) -> Self {
        let findings_remain = match self.next {
            NextStep::ReReview => true,
            NextStep::HandBack => self.divergence.is_empty(),
            NextStep::Stop | NextStep::AskUser | NextStep::Respond => false,
        };
        if !findings_remain {
            return self;
        }
        let oscillates = self.oscillation_warning.as_ref().filter(|warning| {
            limits
                .oscillation_heads
                .is_some_and(|limit| warning.consecutive_heads >= limit)
        });
        let grown = self
            .diff_growth
            .filter(|_| whole_rounds >= MIN_BLOAT_ROUNDS)
            .and_then(|growth| u64::try_from(growth.delta_lines).ok())
            .filter(|&lines| limits.bloat_lines.is_some_and(|limit| lines >= limit));
        let (cause, reason) = match (oscillates, grown) {
            (Some(warning), _) => (
                LoopStopCause::Oscillation,
                format!(
                    "{}; simplify the shared boundary before another fix",
                    warning.reason
                ),
            ),
            (None, Some(lines)) => (
                LoopStopCause::Bloat,
                format!(
                    "the PR grew by {lines} changed lines during the review loop; simplify it before another fix"
                ),
            ),
            (None, None) => return self,
        };
        let stopped = Self {
            stop_cause: Some(cause),
            ..self
        };
        if stopped.next == NextStep::HandBack {
            stopped
        } else {
            stopped.then(NextStep::HandBack, reason)
        }
    }
}

fn oscillation(
    history: &LoopHistory,
    scope: ReviewScope,
    head_sha: &str,
    settled: &SettledReview,
) -> Option<OscillationWarning> {
    let recurrence = recurring_findings(&history.rounds, scope, head_sha, settled)?;
    let how = match recurrence.granularity {
        RecurrenceGranularity::Lineage => "the reviewer raised an earlier blocking finding again",
        RecurrenceGranularity::Hotspot => "blocking findings hit the same place",
        RecurrenceGranularity::File => "blocking findings hit the same file",
    };
    let paths: BTreeSet<_> = recurrence
        .findings
        .iter()
        .filter_map(|f| f.path.as_deref().and_then(normalized_path))
        .collect();
    Some(OscillationWarning {
        consecutive_heads: recurrence.heads,
        granularity: Some(recurrence.granularity),
        finding_ids: recurrence.findings.iter().map(|f| f.id.clone()).collect(),
        paths: paths.into_iter().collect(),
        reason: format!("{how} on {} consecutive reviewed heads", recurrence.heads),
    })
}

/// Decides after a review that `history` does not hold yet.
pub fn after_review(
    history: &LoopHistory,
    (scope, current_head_sha, changed_lines): (ReviewScope, &str, Option<u64>),
    round: u32,
    settled: &SettledReview,
    limits: LoopLimits,
) -> LoopDecision {
    LoopDecision {
        oscillation_warning: oscillation(history, scope, current_head_sha, settled),
        diff_growth: changed_lines
            .filter(|_| reviews_whole_pr(scope))
            .and_then(|lines| DiffGrowth::between(initial_lines(&history.rounds)?, lines)),
        ..review_decision(history, scope, round, settled, limits.max_rounds)
    }
    .stops_spiralling(limits, whole_pr_rounds(&history.rounds))
}

fn review_decision(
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
    let open = open_findings(&history.rounds);
    if open.is_empty() {
        return decision.then(
            NextStep::Stop,
            "every blocking finding of the loop is settled, so the discussion approves the PR",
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

    const fn capped(max_rounds: u32) -> LoopLimits {
        LoopLimits {
            max_rounds,
            oscillation_heads: None,
            bloat_lines: None,
        }
    }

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
                Stop,
                vec![],
            ),
            (
                "advice",
                vec![],
                Full,
                0,
                vec![finding("", Low, None)],
                Stop,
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
            let got = after_review(&history, (scope, "head9", None), 9, &settled, capped(3));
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
    fn blockers_that_recur_on_consecutive_heads_warn_without_changing_the_decision() {
        use FindingSeverity::Medium;
        use ReviewScope::{FollowUp, Rebase};
        let at = |id: &str, line, previous| ReviewFinding {
            line,
            ..finding(id, Medium, previous)
        };
        let elsewhere = |previous| ReviewFinding {
            path: Some("src/other.rs".to_owned()),
            ..at("", Some(3), previous)
        };
        let near = || vec![at("", Some(20), None)];
        let first = || refused(1, vec![at("1.1", Some(3), None)], vec![]);
        let on = |head: &str, mut round: LoopRound| {
            head.clone_into(&mut round.record.head_sha);
            round
        };
        let scoped = |scope, round| LoopRound { scope, ..round };
        let approval = |number| round(number, ReviewVerdict::Approve, vec![], vec![]);
        let carried = || {
            let rounds = vec![first()];
            let answer = settle_review(2, vec![], vec![], &open_findings(&rounds));
            assert_eq!(answer.ignored, 1);
            vec![rounds[0].clone(), refused(2, answer.findings, vec![])]
        };
        let closed_as = |disposition| {
            let turns = vec![turn("1.1", Reviewer, disposition, "closed")];
            vec![refused(1, vec![at("1.1", Some(3), None)], turns)]
        };
        let failed = LoopRound {
            completed: false,
            ..refused(2, vec![at("2.1", Some(3), None)], vec![])
        };
        let failed_with = |previous, turns| LoopRound {
            completed: false,
            ..refused(2, vec![at("2.1", Some(900), previous)], turns)
        };
        let retried = |turns| {
            let mut rounds = carried();
            rounds[1].turns = turns;
            vec![rounds[0].clone(), on("head1", rounds[1].clone())]
        };
        let marked = |previous| ReviewFinding {
            body: carried()[1].record.findings[0].body.clone(),
            ..at("", Some(3), previous)
        };
        let again = |previous| vec![elsewhere(Some(previous))];
        let warned = |heads, path: &str| Some((heads, vec!["9.1".to_owned()], path.to_owned()));
        let (lib, other) = ("src/lib.rs", "src/other.rs");
        for (name, rounds, scope, findings, next, expected) in [
            (
                "lineage",
                vec![first()],
                FollowUp,
                again("1.1"),
                ReReview,
                warned(2, other),
            ),
            (
                "same place",
                vec![first()],
                FollowUp,
                near(),
                ReReview,
                warned(2, lib),
            ),
            (
                "three heads",
                vec![first(), refused(2, vec![at("2.1", Some(12), None)], vec![])],
                FollowUp,
                near(),
                ReReview,
                warned(3, lib),
            ),
            (
                "three heads by lineage alone",
                vec![
                    first(),
                    refused(
                        2,
                        vec![ReviewFinding {
                            id: "2.1".to_owned(),
                            ..elsewhere(Some("1.1"))
                        }],
                        vec![],
                    ),
                ],
                FollowUp,
                vec![at("", None, Some("2.1"))],
                ReReview,
                warned(3, lib),
            ),
            (
                "an unrelated round ends the streak",
                vec![
                    first(),
                    refused(
                        2,
                        vec![ReviewFinding {
                            id: "2.1".to_owned(),
                            ..elsewhere(None)
                        }],
                        vec![],
                    ),
                ],
                FollowUp,
                vec![elsewhere(None)],
                ReReview,
                warned(2, other),
            ),
            (
                "a fix that broke the same place",
                closed_as(Resolved),
                FollowUp,
                near(),
                ReReview,
                warned(2, lib),
            ),
            (
                "a withdrawn finding",
                closed_as(Withdrawn),
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "another place in the file",
                vec![first()],
                FollowUp,
                vec![at("", Some(24), None)],
                ReReview,
                warned(2, lib),
            ),
            (
                "another file",
                vec![first()],
                FollowUp,
                vec![elsewhere(None)],
                ReReview,
                None,
            ),
            (
                "no line",
                vec![first()],
                FollowUp,
                vec![at("", None, None)],
                ReReview,
                warned(2, lib),
            ),
            (
                "the answer ignored it",
                vec![first()],
                FollowUp,
                vec![],
                ReReview,
                None,
            ),
            (
                "carried over, then raised",
                carried(),
                FollowUp,
                again("2.1"),
                ReReview,
                None,
            ),
            (
                "carried over, same place",
                carried(),
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "same head",
                vec![on("HEAD9", first())],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "same head after another",
                vec![
                    first(),
                    on("head9", refused(2, vec![at("2.1", Some(3), None)], vec![])),
                ],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "unknown head",
                vec![on("", first())],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            ("CI fix", vec![first()], CiFix, near(), ReReview, None),
            ("rebase", vec![first()], Rebase, near(), ReReview, None),
            (
                "earlier CI fix",
                vec![scoped(CiFix, first())],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "CI fix between",
                vec![first(), scoped(CiFix, refused(2, vec![], vec![]))],
                FollowUp,
                near(),
                ReReview,
                warned(2, lib),
            ),
            (
                "failed review between",
                vec![first(), on("head9", failed)],
                FollowUp,
                near(),
                ReReview,
                warned(2, lib),
            ),
            (
                "a retry of an earlier head",
                vec![
                    first(),
                    refused(2, vec![at("2.1", Some(3), None)], vec![]),
                    on("HEAD2", refused(3, vec![at("3.1", Some(3), None)], vec![])),
                ],
                FollowUp,
                near(),
                ReReview,
                warned(3, lib),
            ),
            (
                "a retry that ignored the finding",
                retried(vec![]),
                FollowUp,
                again("2.1"),
                ReReview,
                warned(2, other),
            ),
            (
                "a retry whose carried finding was withdrawn",
                retried(vec![turn("2.1", Reviewer, Withdrawn, "right")]),
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "an earlier head again",
                vec![
                    on("head9", first()),
                    refused(2, vec![at("2.1", Some(3), None)], vec![]),
                ],
                FollowUp,
                near(),
                ReReview,
                warned(2, lib),
            ),
            (
                "raised by a failed review between",
                vec![first(), failed_with(Some("1.1"), vec![])],
                FollowUp,
                again("2.1"),
                ReReview,
                warned(2, other),
            ),
            (
                "raised by a CI fix between",
                vec![
                    first(),
                    scoped(
                        CiFix,
                        refused(2, vec![at("2.1", None, Some("1.1"))], vec![]),
                    ),
                ],
                FollowUp,
                again("2.1"),
                ReReview,
                warned(2, other),
            ),
            (
                "first raised by a failed review",
                vec![first(), failed_with(None, vec![])],
                FollowUp,
                again("2.1"),
                ReReview,
                None,
            ),
            (
                "withdrawn after a failed review raised it",
                vec![
                    first(),
                    failed_with(Some("1.1"), vec![turn("2.1", Reviewer, Withdrawn, "right")]),
                ],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            (
                "raised before an approval and by a failed review after it",
                vec![
                    first(),
                    approval(2),
                    LoopRound {
                        completed: false,
                        ..refused(3, vec![at("3.1", Some(900), Some("1.1"))], vec![])
                    },
                ],
                FollowUp,
                again("3.1"),
                ReReview,
                None,
            ),
            (
                "an ID that two rounds share",
                vec![
                    first(),
                    refused(2, vec![at("1.1", Some(900), None)], vec![]),
                ],
                FollowUp,
                again("2/1.1"),
                ReReview,
                warned(3, other),
            ),
            (
                "the answer marks its finding as carried over",
                vec![first()],
                FollowUp,
                vec![marked(Some("1.1"))],
                ReReview,
                None,
            ),
            (
                "only the finding without the marker counts",
                vec![first()],
                Full,
                vec![at("", Some(3), Some("1.1")), marked(None)],
                ReReview,
                warned(2, lib),
            ),
            (
                "approval between",
                vec![first(), scoped(CiFix, approval(2))],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            ("no earlier round", vec![], Full, near(), ReReview, None),
            (
                "advice",
                vec![first()],
                FollowUp,
                vec![finding("", Low, None)],
                ReReview,
                None,
            ),
            (
                "advice before",
                vec![refused(1, vec![finding("1.1", Low, None)], vec![])],
                FollowUp,
                near(),
                ReReview,
                None,
            ),
            ("approval", vec![], FollowUp, vec![], Stop, None),
            (
                "divergence",
                vec![first()],
                FollowUp,
                vec![divergence("")],
                HandBack,
                warned(2, lib),
            ),
            (
                "repeated dispute",
                vec![refused(
                    1,
                    vec![at("1.1", Some(3), None)],
                    vec![turn("1.1", Implementer, Discuss, "by design")],
                )],
                FollowUp,
                again("1.1"),
                AskUser,
                warned(2, other),
            ),
        ] {
            let mut history = LoopHistory {
                rounds,
                ..LoopHistory::default()
            };
            let open = open_findings(&history.rounds);
            let settled = settle_review(9, findings, vec![], &open);
            let got = after_review(&history, (scope, "head9", None), 9, &settled, capped(3));
            assert_eq!(got.next, next, "{name}");
            let warning = got.oscillation_warning.map(|warning| {
                assert!(!warning.reason.is_empty(), "{name}");
                (
                    warning.consecutive_heads,
                    warning.finding_ids,
                    warning.paths.join(","),
                )
            });
            assert_eq!(warning, expected, "{name}");

            history.spent.rounds = 2;
            let spent = after_review(&history, (scope, "head9", None), 9, &settled, capped(3));
            let at_cap = if next == ReReview { HandBack } else { next };
            assert_eq!(spent.next, at_cap, "{name} at the cap");
            assert_eq!(
                spent.oscillation_warning.is_some(),
                expected.is_some(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_configured_recurrence_limit_explains_only_a_stop_for_remaining_findings() {
        let streak = |heads: u32| -> Vec<_> {
            (1..heads)
                .map(|n| refused(n, vec![finding(&format!("{n}.1"), High, None)], vec![]))
                .collect()
        };
        let disputed = || {
            let turns = vec![turn("1.1", Implementer, Discuss, "by design")];
            vec![refused(1, vec![finding("1.1", High, None)], turns)]
        };
        let again = || vec![finding("", High, None)];
        let oscillation = Some(LoopStopCause::Oscillation);
        for (name, rounds, spent, findings, limit, heads, next, cause) in [
            ("off", streak(3), 0, again(), None, Some(3), ReReview, None),
            (
                "off, last round",
                streak(3),
                2,
                again(),
                None,
                Some(3),
                HandBack,
                None,
            ),
            (
                "below the limit",
                streak(2),
                0,
                again(),
                Some(3),
                Some(2),
                ReReview,
                None,
            ),
            (
                "at the limit",
                streak(3),
                0,
                again(),
                Some(3),
                Some(3),
                HandBack,
                oscillation,
            ),
            (
                "above the limit",
                streak(3),
                0,
                again(),
                Some(2),
                Some(3),
                HandBack,
                oscillation,
            ),
            (
                "last round",
                streak(3),
                2,
                again(),
                Some(2),
                Some(3),
                HandBack,
                oscillation,
            ),
            (
                "repeated dispute in the last round",
                disputed(),
                2,
                vec![finding("", High, Some("1.1"))],
                Some(2),
                Some(2),
                AskUser,
                None,
            ),
            ("approval", streak(3), 0, vec![], Some(2), None, Stop, None),
            (
                "divergence",
                streak(3),
                0,
                vec![finding("", High, None), divergence("")],
                Some(2),
                Some(3),
                HandBack,
                None,
            ),
            (
                "repeated dispute",
                disputed(),
                0,
                vec![finding("", High, Some("1.1"))],
                Some(2),
                Some(2),
                AskUser,
                None,
            ),
        ] {
            let history = LoopHistory {
                spent: SpentReviews {
                    rounds: spent,
                    ..SpentReviews::default()
                },
                rounds,
                ..LoopHistory::default()
            };
            let open = if findings.is_empty() {
                vec![]
            } else {
                open_findings(&history.rounds)
            };
            let settled = settle_review(9, findings, vec![], &open);
            let mut limits = capped(3);
            limits.oscillation_heads = limit;
            let got = after_review(&history, (Full, "head9", None), 9, &settled, limits);
            assert_eq!((got.next, got.stop_cause), (next, cause), "{name}");
            let warned = got.oscillation_warning.map(|w| w.consecutive_heads);
            assert_eq!(warned, heads, "{name}");
        }
    }

    #[test]
    fn findings_share_a_place_only_when_their_paths_name_one_file() {
        use RecurrenceGranularity::{File, Hotspot};
        let warned = |old: &str, new: &str, line| {
            let at = |id, path: &str, line| ReviewFinding {
                path: Some(path.to_owned()),
                line: Some(line),
                ..finding(id, High, None)
            };
            let history = LoopHistory {
                rounds: vec![refused(1, vec![at("1.1", old, 3)], vec![])],
                ..LoopHistory::default()
            };
            let settled = settle_review(2, vec![at("", new, line)], vec![], &[]);
            let got = after_review(&history, (Full, "head2", None), 2, &settled, capped(3));
            got.oscillation_warning
                .map(|warning| (warning.paths, warning.granularity.unwrap()))
        };
        let lib = "src/lib.rs";
        for spelling in [
            lib,
            "./src/lib.rs",
            "src/./lib.rs",
            "src//lib.rs",
            ".//src/lib.rs",
            "/src/lib.rs",
            " src/lib.rs\n",
        ] {
            for (old, new) in [(spelling, lib), (lib, spelling)] {
                for (line, granularity) in [(23, Hotspot), (24, File)] {
                    let expected = Some((vec![lib.to_owned()], granularity));
                    assert_eq!(warned(old, new, line), expected, "{old:?} {new:?}");
                }
            }
        }
        for (old, new) in [
            ("", "./"),
            ("", ""),
            ("/", "."),
            (" ", "./"),
            (lib, "src/Lib.rs"),
            (lib, "lib.rs"),
            (lib, "src/.lib.rs"),
            (lib, "../src/lib.rs"),
        ] {
            assert_eq!(warned(old, new, 3), None, "{old:?} {new:?}");
        }
    }

    #[test]
    fn a_streak_is_as_close_as_the_closest_chain_that_spans_it() {
        use RecurrenceGranularity::{File, Hotspot, Lineage};
        const PERF: &str = "crates/foreman-reviewerd/src/performance.rs";
        let at = |id: &str, (path, line): (&str, u32), previous| ReviewFinding {
            path: Some(path.to_owned()),
            line: Some(line),
            ..finding(id, High, previous)
        };
        for (chain, links, heads, granularity) in [
            ([(PERF, 417), (PERF, 348), (PERF, 252)], false, 3, File),
            ([("a", 10), ("a", 11), ("a", 300)], false, 3, File),
            ([("a", 10), ("a", 300), ("a", 301)], false, 3, File),
            ([("a", 10), ("a", 11), ("a", 12)], false, 3, Hotspot),
            ([("a", 10), ("a", 11), ("c", 9)], false, 2, Hotspot),
            ([("a", 10), ("a", 11), ("c", 9)], true, 3, Hotspot),
            ([("a", 10), ("a", 300), ("c", 9)], true, 3, File),
            ([("c", 10), ("a", 11), ("c", 9)], true, 2, Lineage),
        ] {
            let second = vec![at("2.1", chain[1], None), at("2.2", ("b", 50), None)];
            let history = LoopHistory {
                rounds: vec![
                    refused(1, vec![at("1.1", chain[0], None)], vec![]),
                    refused(2, second, vec![]),
                ],
                ..LoopHistory::default()
            };
            let raised = vec![
                at("", chain[2], links.then_some("2.1")),
                at("", ("b", 51), None),
            ];
            let settled = settle_review(3, raised, vec![], &open_findings(&history.rounds));
            let mut limits = capped(5);
            limits.oscillation_heads = Some(3);
            let got = after_review(&history, (Full, "head3", None), 3, &settled, limits);
            let stops = (heads == 3).then_some(LoopStopCause::Oscillation);
            assert_eq!(got.stop_cause, stops, "{chain:?} {links}");
            assert_eq!(got.next == HandBack, stops.is_some(), "{chain:?}");
            let warning = got.oscillation_warning.unwrap();
            let streak = (warning.consecutive_heads, warning.granularity.unwrap());
            assert_eq!(streak, (heads, granularity), "{chain:?} {links}");
        }
    }

    #[test]
    fn growth_over_two_earlier_reviews_stops_a_loop_with_open_findings() {
        let decide =
            |(rounds, initial): (u32, u64), severity, lines, spent, findings, bloat_lines| {
                let earlier = |number| LoopRound {
                    changed_lines: Some(initial),
                    ..refused(
                        number,
                        vec![finding(&format!("{number}.1"), severity, None)],
                        vec![turn(&format!("{number}.1"), Implementer, Discuss, "no")],
                    )
                };
                let mut history = LoopHistory {
                    rounds: (1..=rounds).map(earlier).collect(),
                    ..LoopHistory::default()
                };
                history.spent.rounds = spent;
                let settled = settle_review(9, findings, vec![], &open_findings(&history.rounds));
                let mut limits = capped(5);
                limits.bloat_lines = bloat_lines;
                let got = after_review(&history, (Full, "head9", Some(lines)), 9, &settled, limits);
                (got.next, got.stop_cause)
            };
        let bloat = Some(LoopStopCause::Bloat);
        let pr_2189 = (3, 2_170);
        for (earlier, lines, spent, limit, next, cause) in [
            (pr_2189, 2_849, 3, Some(600), HandBack, bloat),
            (pr_2189, 2_849, 3, None, ReReview, None),
            ((2, 100), 700, 2, Some(600), HandBack, bloat),
            ((2, 100), 699, 2, Some(600), ReReview, None),
            ((2, 100), 700, 4, Some(600), HandBack, bloat),
            ((2, 100), 150, 2, Some(50), HandBack, bloat),
            ((1, 100), 9_000, 1, Some(600), ReReview, None),
            ((2, 9_000), 100, 2, Some(600), ReReview, None),
        ] {
            let got = decide(
                earlier,
                Low,
                lines,
                spent,
                vec![finding("", High, None)],
                limit,
            );
            assert_eq!(got, (next, cause), "{earlier:?} {lines} {spent} {limit:?}");
        }
        for (severity, findings, next) in [
            (Low, vec![], Stop),
            (Low, vec![divergence("")], HandBack),
            (High, vec![finding("", High, Some("3.1"))], AskUser),
        ] {
            let got = decide(pr_2189, severity, 2_849, 4, findings, Some(600));
            assert_eq!(got, (next, None));
        }
    }

    #[test]
    fn a_warning_by_lineage_names_no_empty_path() {
        let blank = |id, path: &str, previous| ReviewFinding {
            path: Some(path.to_owned()),
            ..finding(id, High, previous)
        };
        let history = LoopHistory {
            rounds: vec![refused(1, vec![blank("1.1", "", None)], vec![])],
            ..LoopHistory::default()
        };
        let open = open_findings(&history.rounds);
        let settled = settle_review(2, vec![blank("", "./", Some("1.1"))], vec![], &open);
        let got = after_review(&history, (Full, "head2", None), 2, &settled, capped(3));
        let warning = got.oscillation_warning.unwrap();
        assert_eq!(warning.finding_ids, ["2.1"]);
        assert!(warning.paths.is_empty(), "{:?}", warning.paths);
        assert_eq!(warning.granularity, Some(RecurrenceGranularity::Lineage));
    }

    #[test]
    fn each_finding_of_a_large_review_is_matched_with_the_one_it_raises() {
        const COUNT: u32 = 200;
        let findings = |round: u32| -> Vec<_> {
            (1..=COUNT)
                .map(|n| ReviewFinding {
                    path: Some(format!("{round}/{n}.rs")),
                    ..finding(
                        &format!("{round}.{n}"),
                        High,
                        (round > 1 && n % 2 == 0)
                            .then(|| format!("{}.{}", round - 1, COUNT + 1 - n))
                            .as_deref(),
                    )
                })
                .collect()
        };
        let history = LoopHistory {
            rounds: vec![refused(1, findings(1), vec![])],
            ..LoopHistory::default()
        };
        let open = open_findings(&history.rounds);
        let settled = settle_review(2, findings(2), vec![], &open);
        let got = after_review(&history, (Full, "head2", None), 2, &settled, capped(3));
        let expected: Vec<_> = (2..=COUNT).step_by(2).map(|n| format!("2.{n}")).collect();
        assert_eq!(got.oscillation_warning.unwrap().finding_ids, expected);
    }

    #[test]
    fn a_withdrawal_in_the_same_answer_does_not_warn() {
        let rounds = vec![refused(1, vec![finding("1.1", High, None)], vec![])];
        for (disposition, warns) in [(Resolved, true), (Withdrawn, false)] {
            let resolution = crate::store::FindingResolution {
                finding: "1.1".to_owned(),
                disposition,
                reply: "closed".to_owned(),
            };
            let history = LoopHistory {
                rounds: rounds.clone(),
                ..LoopHistory::default()
            };
            let raised = vec![finding("", High, None)];
            let settled = settle_review(2, raised, vec![resolution], &open_findings(&rounds));
            let got = after_review(&history, (Full, "head2", None), 2, &settled, capped(3));
            assert_eq!(got.oscillation_warning.is_some(), warns, "{disposition:?}");
        }
    }

    #[test]
    fn a_decision_stored_without_a_warning_reads_and_writes_back_unchanged() {
        let stored = r#"{"next":"re_review","reason":"findings remain","round":2,"max_rounds":5,"rounds_left":3}"#;
        let decision: LoopDecision = serde_json::from_str(stored).unwrap();
        assert_eq!(decision.oscillation_warning, None);
        assert_eq!(decision.diff_growth, None);
        assert_eq!(decision.stop_cause, None);
        assert_eq!(serde_json::to_string(&decision).unwrap(), stored);
    }

    #[test]
    fn growth_compares_whole_pr_reviews_with_the_first_since_the_last_approval() {
        use ReviewScope::{FollowUp, NewLoop, Rebase};
        let sized = |number, changed_lines| LoopRound {
            changed_lines,
            ..refused(number, vec![finding("", High, None)], vec![])
        };
        let scoped = |scope, round| LoopRound { scope, ..round };
        let unfinished = |round| LoopRound {
            completed: false,
            ..round
        };
        let approval = || LoopRound {
            changed_lines: Some(50),
            ..round(2, ReviewVerdict::Approve, vec![], vec![])
        };
        let thousand = || vec![sized(1, Some(1_000))];
        for (name, rounds, scope, lines, expected) in [
            (
                "grown",
                thousand(),
                FollowUp,
                Some(1_500),
                Some((1_000, 500, 50)),
            ),
            (
                "shrunk",
                thousand(),
                Full,
                Some(800),
                Some((1_000, -200, -20)),
            ),
            (
                "unchanged",
                thousand(),
                NewLoop,
                Some(1_000),
                Some((1_000, 0, 0)),
            ),
            (
                "emptied",
                thousand(),
                FollowUp,
                Some(0),
                Some((1_000, -1_000, -100)),
            ),
            ("size unknown now", thousand(), FollowUp, None, None),
            ("CI fix", thousand(), CiFix, Some(1_500), None),
            ("rebase", thousand(), Rebase, Some(1_500), None),
            ("first review", vec![], Full, Some(1_500), None),
            (
                "unknown first size",
                vec![sized(1, None), sized(2, Some(1_000))],
                FollowUp,
                Some(1_500),
                None,
            ),
            (
                "zero first size",
                vec![sized(1, Some(0))],
                FollowUp,
                Some(9),
                None,
            ),
            (
                "compared with the first of several",
                vec![sized(1, Some(100)), sized(2, Some(300))],
                FollowUp,
                Some(400),
                Some((100, 300, 300)),
            ),
            (
                "skipped rounds",
                vec![
                    scoped(CiFix, sized(1, Some(1))),
                    scoped(Rebase, sized(2, Some(2))),
                    unfinished(sized(3, Some(3))),
                    sized(4, Some(100)),
                ],
                FollowUp,
                Some(150),
                Some((100, 50, 50)),
            ),
            (
                "only an approval before",
                vec![sized(1, Some(10)), approval()],
                Full,
                Some(100),
                None,
            ),
            (
                "unknown size after an approval",
                vec![sized(1, Some(10)), approval(), sized(3, None)],
                FollowUp,
                Some(100),
                None,
            ),
            (
                "known size after an approval",
                vec![sized(1, Some(10)), approval(), sized(3, Some(80))],
                FollowUp,
                Some(100),
                Some((80, 20, 25)),
            ),
            (
                "largest growth",
                vec![sized(1, Some(1))],
                FollowUp,
                Some(u64::MAX),
                Some((1, i64::MAX, i64::MAX)),
            ),
            (
                "largest shrinkage",
                vec![sized(1, Some(u64::MAX))],
                FollowUp,
                Some(0),
                Some((u64::MAX, i64::MIN, -100)),
            ),
        ] {
            let history = LoopHistory {
                rounds,
                ..LoopHistory::default()
            };
            let settled = settle_review(9, vec![finding("", High, None)], vec![], &[]);
            let got = after_review(&history, (scope, "head9", lines), 9, &settled, capped(3));
            assert_eq!(got.next, ReReview, "{name}");
            let growth = got.diff_growth.map(|growth| {
                assert_eq!(Some(growth.current_lines), lines, "{name}");
                (growth.initial_lines, growth.delta_lines, growth.growth_pct)
            });
            assert_eq!(growth, expected, "{name}");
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
                "a low finding of the round is unanswered",
                vec![refused(
                    1,
                    vec![finding("1.1", High, None), finding("1.2", Low, None)],
                    vec![closed("1.1")],
                )],
                1,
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
