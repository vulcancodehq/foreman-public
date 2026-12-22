//! What earlier rounds of a review loop leave for the next one: which findings are still open, what
//! the reviewer model is told about them, and how its answer settles them.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use uuid::Uuid;

use crate::context::clip_middle;
use crate::store::{
    DiscussionActor, DiscussionTurnRecord, FindingCategory, FindingDisposition, FindingResolution,
    FindingSeverity, LoopRound, ReviewFinding, ReviewVerdict, SettledFinding, is_closed_by,
};

pub const MAX_HISTORY_BYTES: usize = 64 * 1024;
const MAX_FIELD_BYTES: usize = 8_000;

/// Enough to name a finding when every other text is left out.
const MIN_TITLE_BYTES: usize = 200;
const MAX_SHOWN_EXCHANGES: usize = 6;
const MAX_CARRIED_BYTES: usize = 4_000;
const MAX_ALL_CARRIED_BYTES: usize = 128 * 1024;

const CARRIED_OVER: &str = "This review did not settle the finding, so it stays open.";

/// A finding that the reviewer has neither closed nor raised again since its last approval.
#[derive(Debug, Clone)]
pub struct OpenFinding<'a> {
    pub round: u32,
    /// What the reviewer model calls the finding.
    pub label: String,
    pub finding: &'a ReviewFinding,
}

/// Qualifies an ID with its round when historical rounds share it.
struct Labels<'a>(HashMap<&'a str, usize>);

impl<'a> Labels<'a> {
    fn new(rounds: &'a [LoopRound]) -> Self {
        let mut uses = HashMap::new();
        for finding in rounds.iter().flat_map(|r| &r.record.findings) {
            *uses.entry(finding.id.as_str()).or_default() += 1;
        }
        Self(uses)
    }

    fn of(&self, round: &LoopRound, finding: &ReviewFinding) -> String {
        if self.0[finding.id.as_str()] > 1 {
            format!("{}/{}", round.record.round, finding.id)
        } else {
            finding.id.clone()
        }
    }
}

/// Finds an open finding by its label, or by an ID that only one of them has.
fn position_of(open: &[OpenFinding<'_>], reference: &str) -> Option<usize> {
    let only = |matches: &dyn Fn(&OpenFinding<'_>) -> bool| {
        let mut found = open.iter().enumerate().filter(|(_, o)| matches(o));
        found
            .next()
            .filter(|_| found.next().is_none())
            .map(|(i, _)| i)
    };
    only(&|o| o.label == reference).or_else(|| only(&|o| o.finding.id == reference))
}

/// A review answer after the daemon made it agree with itself and with the earlier rounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledReview {
    pub verdict: ReviewVerdict,
    /// The answer's own findings, then those that it ignored.
    pub findings: Vec<ReviewFinding>,
    pub ignored: usize,
    pub resolutions: Vec<SettledFinding>,
}

impl SettledReview {
    /// The findings that the reviewer model itself raised.
    pub fn raised_findings(&self) -> &[ReviewFinding] {
        &self.findings[..self.findings.len() - self.ignored]
    }
}

pub fn turns_of<'a>(
    round: &'a LoopRound,
    finding: &'a ReviewFinding,
) -> impl Iterator<Item = &'a DiscussionTurnRecord> {
    round
        .turns
        .iter()
        .filter(move |turn| turn.finding_id == finding.id)
}

fn is_closed(round: &LoopRound, finding: &ReviewFinding) -> bool {
    is_closed_by(turns_of(round, finding))
}

/// The implementer's last argument when the finding called `label` was disputed, as last recorded by
/// `pair respond`. An answer still stands when a later round only carried the finding over.
pub fn disputed_before<'a>(rounds: &'a [LoopRound], label: &str) -> Option<&'a str> {
    let (position, argument) = last_position(rounds, label)?;
    (position == FindingDisposition::Discuss).then_some(argument)
}

/// Whether the implementer's last position on the finding called `label` disputed or deferred it, so
/// that the reviewer's decision answers an argument.
pub fn argued_before(rounds: &[LoopRound], label: &str) -> bool {
    last_position(rounds, label).is_some_and(|(position, _)| {
        matches!(
            position,
            FindingDisposition::Discuss | FindingDisposition::Maintained
        )
    })
}

/// The implementer's last recorded position on the finding called `label`, with their last message.
fn last_position<'a>(
    rounds: &'a [LoopRound],
    label: &str,
) -> Option<(FindingDisposition, &'a str)> {
    let (mut label, mut earlier) = (label, rounds);
    loop {
        let labels = Labels::new(earlier);
        let (index, finding) = earlier
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, round)| {
                let mut findings = round.record.findings.iter();
                findings
                    .find(|finding| labels.of(round, finding) == label)
                    .map(|finding| (index, finding))
            })?;
        let answers = || {
            turns_of(&earlier[index], finding)
                .filter(|turn| turn.actor == DiscussionActor::Implementer)
        };
        if let Some(position) = answers().filter_map(|turn| turn.disposition).last() {
            return answers().last().map(|turn| (position, turn.body.as_str()));
        }
        if !finding.body.ends_with(CARRIED_OVER) {
            return None;
        }
        label = finding.previous.as_deref()?;
        earlier = &earlier[..index];
    }
}

pub fn open_findings(rounds: &[LoopRound]) -> Vec<OpenFinding<'_>> {
    let labels = Labels::new(rounds);
    let mut open: Vec<OpenFinding<'_>> = Vec::new();
    for round in rounds {
        if round.approves() {
            open.clear();
            continue;
        }
        let findings = &round.record.findings;
        let raised: HashSet<usize> = findings
            .iter()
            .filter_map(|f| position_of(&open, f.previous.as_deref()?))
            .collect();
        let mut index = 0..;
        open.retain(|_| index.next().is_some_and(|i| !raised.contains(&i)));
        open.extend(
            findings
                .iter()
                .filter(|finding| !is_closed(round, finding))
                .map(|finding| OpenFinding {
                    round: round.record.round,
                    label: labels.of(round, finding),
                    finding,
                }),
        );
    }
    open
}

/// Numbers the findings, records which open findings the answer closes, and gives the verdict that
/// the findings call for: changes for any `medium` or more severe finding, a comment for `low` ones
/// alone, and otherwise an approval. A divergence is at least `medium`, and a finding that is raised
/// again keeps at least its earlier severity. An open finding that requests changes and that the
/// answer ignores is carried over, so silence cannot approve it.
pub fn settle_review(
    round: u32,
    mut findings: Vec<ReviewFinding>,
    resolutions: Vec<FindingResolution>,
    open: &[OpenFinding<'_>],
) -> SettledReview {
    let mut answered = HashSet::new();
    let mut take = |reference: &str| {
        let index = position_of(open, reference)?;
        answered.insert(index).then(|| &open[index])
    };
    for finding in &mut findings {
        let raised = finding
            .previous
            .take()
            .and_then(|reference| take(&reference));
        if let Some(open) = raised {
            finding.previous = Some(open.label.clone());
            finding.severity = finding.severity.max(open.finding.severity);
        }
    }
    let resolutions = resolutions
        .into_iter()
        .filter_map(|resolution| {
            take(&resolution.finding).map(|open| SettledFinding {
                round: open.round,
                finding_id: open.finding.id.clone(),
                resolution: FindingResolution {
                    finding: open.label.clone(),
                    ..resolution
                },
                turn_id: Uuid::new_v4().to_string(),
            })
        })
        .collect();
    let ignored: Vec<_> = open
        .iter()
        .enumerate()
        .filter(|(index, open)| {
            !answered.contains(index) && open.finding.severity.requests_changes()
        })
        .map(|(_, open)| open)
        .collect();
    let ignored_count = ignored.len();
    let max_body = MAX_CARRIED_BYTES.min(MAX_ALL_CARRIED_BYTES / ignored.len().max(1));
    findings.extend(ignored.into_iter().map(|open| ReviewFinding {
        previous: Some(open.label.clone()),
        line: None,
        body: format!(
            "{}\n\n{CARRIED_OVER}",
            clip_middle(
                open.finding.body.trim_end_matches(CARRIED_OVER).trim_end(),
                max_body
            )
        ),
        ..open.finding.clone()
    }));
    for (index, finding) in findings.iter_mut().enumerate() {
        finding.id = format!("{round}.{}", index + 1);
        if finding.category == FindingCategory::Divergence {
            finding.severity = finding.severity.max(FindingSeverity::Medium);
        }
    }
    SettledReview {
        verdict: if findings.iter().any(|f| f.severity.requests_changes()) {
            ReviewVerdict::RequestChanges
        } else if findings.is_empty() {
            ReviewVerdict::Approve
        } else {
            ReviewVerdict::Comment
        },
        findings,
        ignored: ignored_count,
        resolutions,
    }
}

#[derive(Serialize)]
struct HistoryView<'a> {
    rounds: Vec<RoundView<'a>>,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_findings: usize,
}

#[derive(Serialize)]
struct RoundView<'a> {
    round: u32,
    scope: &'static str,
    head: &'a str,
    verdict: String,
    findings: Vec<FindingView<'a>>,
}

#[derive(Serialize)]
struct FindingView<'a> {
    id: String,
    status: &'static str,
    severity: &'static str,
    category: &'static str,
    previous: Option<&'a str>,
    path: Option<String>,
    line: Option<u32>,
    title: String,
    body: String,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_earlier_exchanges: usize,
    exchanges: Vec<ExchangeView>,
}

#[derive(Serialize)]
struct ExchangeView {
    from: &'static str,
    position: Option<&'static str>,
    message: String,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Implementers and reviewers share one stored vocabulary. These are the words that `pair respond`
/// and the rubric use for it.
fn position(actor: DiscussionActor, disposition: FindingDisposition) -> &'static str {
    match (actor, disposition) {
        (DiscussionActor::Implementer, FindingDisposition::Fix) => "accepted",
        (DiscussionActor::Implementer, FindingDisposition::Discuss) => "disputed",
        (DiscussionActor::Implementer, FindingDisposition::Resolved) => "fixed",
        (DiscussionActor::Implementer, FindingDisposition::Maintained) => "deferred",
        (_, other) => other.as_str(),
    }
}

fn finding_view<'a>(
    id: String,
    finding: &'a ReviewFinding,
    turns: impl Iterator<Item = &'a DiscussionTurnRecord>,
    is_open: bool,
    limit: usize,
) -> FindingView<'a> {
    let clip = |text: &str| clip_middle(text, limit).into_owned();
    let turns: Vec<_> = turns.collect();
    let omitted = turns.len().saturating_sub(MAX_SHOWN_EXCHANGES);
    FindingView {
        id,
        status: if is_open { "open" } else { "settled" },
        severity: finding.severity.as_str(),
        category: finding.category.as_str(),
        previous: finding.previous.as_deref(),
        path: finding.path.as_deref().map(clip),
        line: finding.line,
        title: clip_middle(&finding.title, limit.max(MIN_TITLE_BYTES)).into_owned(),
        body: clip(&finding.body),
        omitted_earlier_exchanges: omitted,
        exchanges: turns[omitted..]
            .iter()
            .map(|turn| ExchangeView {
                from: turn.actor.as_str(),
                position: turn.disposition.map(|d| position(turn.actor, d)),
                message: clip(&turn.body),
            })
            .collect(),
    }
}

/// The JSON the reviewer model reads about earlier rounds. Long texts are shortened first, then
/// settled findings are left out, and open ones last.
pub fn render_history(rounds: &[LoopRound]) -> String {
    let open: HashSet<*const ReviewFinding> = open_findings(rounds)
        .iter()
        .map(|o| std::ptr::from_ref(o.finding))
        .collect();
    let labels = Labels::new(rounds);
    let is_open = |finding: &ReviewFinding| open.contains(&std::ptr::from_ref(finding));
    let newest_first = || rounds.iter().rev().flat_map(|r| &r.record.findings);
    let ranked: Vec<*const ReviewFinding> = newest_first()
        .filter(|f| is_open(f))
        .chain(newest_first().filter(|f| !is_open(f)))
        .map(std::ptr::from_ref)
        .collect();
    let (mut limit, mut kept) = (MAX_FIELD_BYTES, ranked.len());
    loop {
        let shown: HashSet<_> = ranked[..kept].iter().copied().collect();
        let view = HistoryView {
            rounds: rounds
                .iter()
                .map(|round| RoundView {
                    round: round.record.round,
                    scope: round.scope.as_str(),
                    head: &round.record.head_sha,
                    verdict: match (round.completed, round.posted) {
                        (true, _) => round.record.verdict.as_str().to_owned(),
                        (false, true) => {
                            format!(
                                "{}, but its job did not finish",
                                round.record.verdict.as_str()
                            )
                        }
                        (false, false) => "publication was interrupted".to_owned(),
                    },
                    findings: round
                        .record
                        .findings
                        .iter()
                        .filter(|f| shown.contains(&std::ptr::from_ref(*f)))
                        .map(|f| {
                            let id = labels.of(round, f);
                            finding_view(id, f, turns_of(round, f), is_open(f), limit)
                        })
                        .collect(),
                })
                .filter(|round: &RoundView<'_>| !round.findings.is_empty())
                .collect(),
            omitted_findings: ranked.len() - kept,
        };
        let text = serde_json::to_string_pretty(&view).unwrap_or_else(|_| "{}".to_owned());
        if text.len() <= MAX_HISTORY_BYTES || kept == 0 {
            return text;
        }
        if limit > 0 {
            limit = limit * 3 / 4;
        } else {
            kept = kept * 3 / 4;
        }
    }
}

/// The JSON a discussion turn reads about its finding and the exchanges so far.
pub fn render_finding(finding: &ReviewFinding, turns: &[DiscussionTurnRecord]) -> String {
    let mut limit = MAX_FIELD_BYTES;
    loop {
        let view = finding_view(finding.id.clone(), finding, turns.iter(), true, limit);
        let text = serde_json::to_string_pretty(&view).unwrap_or_else(|_| "{}".to_owned());
        if text.len() <= MAX_HISTORY_BYTES || limit == 0 {
            return text;
        }
        limit = limit * 3 / 4;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::{ReviewRoundRecord, ReviewScope};
    use serde_json::Value;

    pub(crate) fn finding(
        id: &str,
        severity: FindingSeverity,
        previous: Option<&str>,
    ) -> ReviewFinding {
        ReviewFinding {
            id: id.to_owned(),
            severity,
            category: FindingCategory::Defect,
            path: Some("src/lib.rs".to_owned()),
            line: Some(3),
            title: format!("title {id}"),
            body: format!("body {id}"),
            previous: previous.map(str::to_owned),
        }
    }

    pub(crate) fn turn(
        finding: &str,
        actor: DiscussionActor,
        disposition: FindingDisposition,
        body: &str,
    ) -> DiscussionTurnRecord {
        DiscussionTurnRecord {
            discussion_id: String::new(),
            loop_id: String::new(),
            round: 1,
            finding_id: finding.to_owned(),
            exchange_index: 1,
            actor,
            body: body.to_owned(),
            disposition: Some(disposition),
            created_at: 0,
        }
    }

    pub(crate) fn round(
        number: u32,
        verdict: ReviewVerdict,
        findings: Vec<ReviewFinding>,
        turns: Vec<DiscussionTurnRecord>,
    ) -> LoopRound {
        LoopRound {
            record: ReviewRoundRecord {
                loop_id: String::new(),
                round: number,
                job_id: String::new(),
                head_sha: format!("head{number}"),
                base_sha: String::new(),
                base_ref_name: "main".to_owned(),
                merge_base_sha: String::new(),
                verdict,
                findings,
                review_url: None,
                session_id: None,
                created_at: 0,
            },
            scope: ReviewScope::Full,
            completed: true,
            posted: true,
            turns,
        }
    }

    #[test]
    fn a_finding_stays_open_until_the_reviewer_closes_it_or_raises_it_again() {
        use DiscussionActor::{Implementer, Reviewer};
        use FindingDisposition::{Maintained, Resolved, Withdrawn};
        use FindingSeverity::High;
        let first = |turns| {
            let findings = ["1.1", "1.2"].map(|id| finding(id, High, None));
            round(1, ReviewVerdict::RequestChanges, findings.into(), turns)
        };
        let again = round(
            2,
            ReviewVerdict::RequestChanges,
            vec![finding("2.1", High, Some("1.1"))],
            vec![],
        );
        let approval = round(3, ReviewVerdict::Approve, vec![], vec![]);
        let interrupted = LoopRound {
            completed: false,
            ..approval.clone()
        };
        let contradictory = round(
            1,
            ReviewVerdict::Approve,
            vec![finding("1.1", High, None)],
            vec![],
        );
        let chosen = |previous| {
            let legacy = vec![finding("2.1", High, None)];
            let next = [("2.1", None), ("2.2", previous)];
            let next = next.map(|(id, previous)| finding(id, High, previous));
            vec![
                round(1, ReviewVerdict::RequestChanges, legacy, vec![]),
                round(2, ReviewVerdict::RequestChanges, next.into(), vec![]),
            ]
        };
        for (name, rounds, open) in [
            ("unanswered", vec![first(vec![])], vec!["1.1", "1.2"]),
            (
                "fix claimed by the implementer",
                vec![first(vec![turn("1.1", Implementer, Resolved, "r")])],
                vec!["1.1", "1.2"],
            ),
            (
                "closed, and maintained",
                vec![first(vec![
                    turn("1.1", Reviewer, Maintained, "r"),
                    turn("1.1", Reviewer, Withdrawn, "r"),
                    turn("1.2", Reviewer, Maintained, "r"),
                ])],
                vec!["1.2"],
            ),
            (
                "raised again",
                vec![first(vec![]), again.clone()],
                vec!["1.2", "2.1"],
            ),
            (
                "approved",
                vec![first(vec![]), again.clone(), approval.clone()],
                vec![],
            ),
            (
                "interrupted approval",
                vec![first(vec![]), interrupted],
                vec!["1.1", "1.2"],
            ),
            ("contradictory approval", vec![contradictory], vec!["1.1"]),
            ("colliding ID", chosen(None), vec!["1/2.1", "2/2.1", "2.2"]),
            (
                "colliding ID raised again",
                chosen(Some("2.1")),
                vec!["2/2.1", "2.2"],
            ),
            (
                "raised after an approval",
                vec![approval, again],
                vec!["2.1"],
            ),
        ] {
            let ids: Vec<_> = open_findings(&rounds)
                .iter()
                .map(|o| o.label.clone())
                .collect();
            assert_eq!(ids, open, "{name}");
        }
    }

    #[test]
    fn the_verdict_follows_the_severity_of_the_findings_and_the_open_ones() {
        use FindingDisposition::Resolved;
        use FindingSeverity::{Blocker, High, Low, Medium};
        use ReviewVerdict::{Approve, Comment, RequestChanges};
        let divergence = |severity| ReviewFinding {
            category: FindingCategory::Divergence,
            ..finding("", severity, None)
        };
        let new = |severity| finding("", severity, None);
        let again = |id, severity| finding("", severity, Some(id));
        let (high, low) = (finding("1.1", High, None), finding("1.2", Low, None));
        for (name, findings, closed, open, settled, previous, severities) in [
            ("none", vec![], vec![], vec![], Approve, vec![], vec![]),
            (
                "medium",
                vec![new(Low), new(Medium)],
                vec![],
                vec![],
                RequestChanges,
                vec![None, None],
                vec![Low, Medium],
            ),
            (
                "blocker",
                vec![new(Blocker)],
                vec![],
                vec![],
                RequestChanges,
                vec![None],
                vec![Blocker],
            ),
            (
                "low only",
                vec![new(Low), new(Low)],
                vec![],
                vec![],
                Comment,
                vec![None, None],
                vec![Low, Low],
            ),
            (
                "divergence",
                vec![divergence(Low)],
                vec![],
                vec![],
                RequestChanges,
                vec![None],
                vec![Medium],
            ),
            (
                "all closed",
                vec![],
                vec!["1.1", "1.2"],
                vec![&high, &low],
                Approve,
                vec![],
                vec![],
            ),
            (
                "ignored",
                vec![],
                vec!["1.2", "9.9"],
                vec![&high, &low],
                RequestChanges,
                vec![Some("1.1")],
                vec![High],
            ),
            (
                "ignored low",
                vec![],
                vec!["1.1"],
                vec![&high, &low],
                Approve,
                vec![],
                vec![],
            ),
            (
                "raised again",
                vec![again("1.1", Blocker)],
                vec!["1.1"],
                vec![&high],
                RequestChanges,
                vec![Some("1.1")],
                vec![Blocker],
            ),
            (
                "raised again as low",
                vec![again("1.1", Low)],
                vec![],
                vec![&high],
                RequestChanges,
                vec![Some("1.1")],
                vec![High],
            ),
            (
                "unknown previous",
                vec![again("7.7", Low)],
                vec!["1.1"],
                vec![&high],
                Comment,
                vec![None],
                vec![Low],
            ),
        ] {
            let open: Vec<_> = open
                .into_iter()
                .map(|finding| OpenFinding {
                    round: 1,
                    label: finding.id.clone(),
                    finding,
                })
                .collect();
            let resolutions = closed.iter().map(|id| FindingResolution {
                finding: (*id).to_owned(),
                disposition: Resolved,
                reply: String::new(),
            });
            let got = settle_review(3, findings, resolutions.collect(), &open);
            assert_eq!(got.verdict, settled, "{name}");
            let got_severities: Vec<_> = got.findings.iter().map(|f| f.severity).collect();
            assert_eq!(got_severities, severities, "{name}");
            let ids: Vec<_> = got.findings.iter().map(|f| f.id.as_str()).collect();
            assert_eq!(ids, ["3.1", "3.2"][..ids.len()], "{name}");
            let raised: Vec<_> = got.findings.iter().map(|f| f.previous.as_deref()).collect();
            assert_eq!(raised, previous, "{name}");
            let recorded = got.resolutions.iter().all(|r| {
                !raised.contains(&Some(r.resolution.finding.as_str()))
                    && r.resolution.finding != "9.9"
            });
            assert!(recorded, "{name}");
        }
    }

    #[test]
    fn history_names_every_open_finding_before_it_drops_any() {
        use DiscussionActor::{Implementer, Reviewer};
        use FindingDisposition::{Discuss, Withdrawn};
        let long = "\"é\n".repeat(700);
        let rounds = |count: usize| {
            let findings = (0..count).map(|n| ReviewFinding {
                body: long.clone(),
                ..finding(&format!("1.{n}"), FindingSeverity::High, None)
            });
            let turns = vec![
                turn("1.0", Implementer, Discuss, &long),
                turn("1.0", Reviewer, Withdrawn, "right"),
            ];
            vec![round(
                1,
                ReviewVerdict::RequestChanges,
                findings.collect(),
                turns,
            )]
        };
        for (count, complete) in [(2, true), (60, true), (500, false)] {
            let text = render_history(&rounds(count));
            assert!(text.len() <= MAX_HISTORY_BYTES, "{count} findings");
            let shown: Value = serde_json::from_str(&text).unwrap();
            let findings = shown["rounds"][0]["findings"].as_array().unwrap();
            assert_eq!(findings.len() == count, complete, "{count} findings");
            let omitted = shown["omitted_findings"].as_u64().unwrap_or(0) as usize;
            assert_eq!(findings.len() + omitted, count);
            if complete {
                assert_eq!(findings[0]["status"], "settled");
                assert_eq!(findings[0]["exchanges"][0]["position"], "disputed");
                assert_eq!(findings[0]["exchanges"][1]["position"], "withdrawn");
            }
            assert_eq!(findings[1]["status"], "open");
        }
    }

    #[test]
    fn many_answers_cannot_push_a_finding_out_of_the_prompt() {
        let finding = finding("1.1", FindingSeverity::High, None);
        let turns: Vec<_> = (0..10_000)
            .map(|n| {
                let text = format!("answer {n}");
                turn(
                    "1.1",
                    DiscussionActor::Implementer,
                    FindingDisposition::Discuss,
                    &text,
                )
            })
            .collect();
        let discussed = render_finding(&finding, &turns);
        let history = render_history(&[round(
            1,
            ReviewVerdict::RequestChanges,
            vec![finding],
            turns,
        )]);
        for text in [&discussed, &history] {
            assert!(text.len() <= MAX_HISTORY_BYTES);
            assert!(text.contains("title 1.1") && text.contains("answer 9999"));
            assert!(!text.contains("answer 1\""));
        }
    }

    #[test]
    fn the_order_of_an_answer_does_not_decide_what_an_ambiguous_reference_means() {
        let legacy = |number| {
            let findings = vec![finding("F1", FindingSeverity::High, None)];
            round(number, ReviewVerdict::RequestChanges, findings, vec![])
        };
        let rounds = [legacy(1), legacy(2)];
        let open = open_findings(&rounds);
        for (references, verdict, closed) in [
            (["1/F1", "F1"], ReviewVerdict::RequestChanges, vec![1]),
            (["F1", "1/F1"], ReviewVerdict::RequestChanges, vec![1]),
            (["2/F1", "1/F1"], ReviewVerdict::Approve, vec![2, 1]),
        ] {
            let resolutions = references.map(|id| FindingResolution {
                finding: id.to_owned(),
                disposition: FindingDisposition::Resolved,
                reply: String::new(),
            });
            let got = settle_review(3, vec![], resolutions.into(), &open);
            assert_eq!(got.verdict, verdict, "{references:?}");
            let stored = got.resolutions.iter().map(|r| {
                assert_eq!(r.finding_id, "F1");
                assert_eq!(r.resolution.finding, format!("{}/F1", r.round));
                r.round
            });
            assert_eq!(stored.collect::<Vec<_>>(), closed, "{references:?}");
        }
    }

    #[test]
    fn interrupted_rounds_are_named_and_empty_ones_take_no_space() {
        let unpublished = |number| LoopRound {
            completed: false,
            posted: false,
            ..round(number, ReviewVerdict::Approve, vec![], vec![])
        };
        let mut rounds: Vec<_> = (2..7_000).map(unpublished).collect();
        rounds[0].record.findings = vec![finding("2.1", FindingSeverity::High, None)];
        let shown: Value = serde_json::from_str(&render_history(&rounds)).unwrap();
        assert_eq!(shown["rounds"].as_array().unwrap().len(), 1);
        let interrupted = shown["rounds"][0]["verdict"].clone();
        rounds[0].posted = true;
        let shown: Value = serde_json::from_str(&render_history(&rounds[..1])).unwrap();
        let unchecked = shown["rounds"][0]["verdict"].clone();
        assert!(!interrupted.to_string().contains("approve"));
        assert!(unchecked.to_string().contains("approve") && unchecked != "approve");
    }
}
