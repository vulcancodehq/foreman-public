//! Split reviews: which reviews run two concern reviewers and a verifier, what the verifier is
//! given, and the checks on its answer.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU64;

use foreman_protocol::wire_enum;
use serde::{Deserialize, Serialize};

use crate::config::ReviewMode;
use crate::store::{CandidateDecision, ReviewFinding, VerifiedCandidate};
use crate::triage::RiskFloor;

wire_enum!(
    "snake_case",
    pub enum ReviewStrategy {
        Single,
        Split,
    }
);

/// How a review of the whole PR runs, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeSelection {
    pub mode: ReviewStrategy,
    #[serde(flatten)]
    pub by: SelectedBy,
    /// Additions plus deletions since the merge base.
    pub lines: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(tag = "by", rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SelectedBy {
    /// Only the first review of a loop selects a mode, because a split one starts up to three sessions.
    /// Under `auto`, the first review of a `new_loop` counts as a later review.
    LaterReview,
    /// `review_mode` is `single` or `split`.
    Config,
    Label {
        label: String,
    },
    RiskFloor {
        risk_floors: Vec<RiskFloor>,
    },
    Docs,
    Lines {
        threshold: Option<NonZeroU64>,
    },
}

/// The first of these that the PR has decides.
const COMPLEXITY_LABELS: [(&str, ReviewStrategy); 4] = [
    ("complexity: xhigh", ReviewStrategy::Split),
    ("complexity: high", ReviewStrategy::Split),
    ("complexity: medium", ReviewStrategy::Single),
    ("complexity: low", ReviewStrategy::Single),
];

pub(crate) fn complexity_label(labels: &[String]) -> Option<(&'static str, ReviewStrategy)> {
    COMPLEXITY_LABELS
        .into_iter()
        .find(|(name, _)| labels.iter().any(|label| label == name))
}

impl ModeSelection {
    pub const fn later_review(lines: u64) -> Self {
        Self {
            mode: ReviewStrategy::Single,
            by: SelectedBy::LaterReview,
            lines,
        }
    }

    /// The mode of the first review of a loop. Under `auto`, a human complexity label decides, then
    /// any of `risk_floors` splits, then a docs-only PR stays single, then the changed lines are
    /// compared with `split_min_lines`.
    pub fn select(
        (review_mode, split_min_lines): (ReviewMode, Option<NonZeroU64>),
        labels: &[String],
        risk_floors: &[RiskFloor],
        docs_only: bool,
        lines: u64,
    ) -> Self {
        let (mode, by) = match review_mode {
            ReviewMode::Single => (ReviewStrategy::Single, SelectedBy::Config),
            ReviewMode::Split => (ReviewStrategy::Split, SelectedBy::Config),
            ReviewMode::Auto => {
                let label = complexity_label(labels);
                match label {
                    Some((label, mode)) => (
                        mode,
                        SelectedBy::Label {
                            label: label.to_owned(),
                        },
                    ),
                    None if !risk_floors.is_empty() => (
                        ReviewStrategy::Split,
                        SelectedBy::RiskFloor {
                            risk_floors: risk_floors.to_vec(),
                        },
                    ),
                    None if docs_only => (ReviewStrategy::Single, SelectedBy::Docs),
                    None => {
                        let mode = if split_min_lines.is_some_and(|min| lines >= min.get()) {
                            ReviewStrategy::Split
                        } else {
                            ReviewStrategy::Single
                        };
                        let by = SelectedBy::Lines {
                            threshold: split_min_lines,
                        };
                        (mode, by)
                    }
                }
            }
        };
        Self { mode, by, lines }
    }
}

/// The review-mode line of a posted review.
impl fmt::Display for ModeSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mode, lines): (&str, _) = (self.mode.into(), self.lines);
        write!(f, "Review mode: {mode} (")?;
        match &self.by {
            SelectedBy::LaterReview => write!(f, "later review, {lines} changed lines"),
            SelectedBy::Config => write!(f, "configured, {lines} changed lines"),
            SelectedBy::Label { label } => write!(f, "human {label} label"),
            SelectedBy::RiskFloor { risk_floors } => {
                let names: Vec<_> = risk_floors.iter().map(|floor| floor.as_str()).collect();
                write!(f, "risk floor: {}; {lines} changed lines", names.join(", "))
            }
            SelectedBy::Docs => write!(f, "docs-only PR, {lines} changed lines"),
            SelectedBy::Lines {
                threshold: Some(min),
            } => write!(f, "{lines} changed lines, threshold {min}"),
            SelectedBy::Lines { threshold: None } => {
                write!(f, "{lines} changed lines, no threshold")
            }
        }?;
        f.write_str(").")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, strum::Display)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Concern {
    Correctness,
    Compatibility,
}

impl Concern {
    pub const ALL: [Self; 2] = [Self::Correctness, Self::Compatibility];

    /// What its reviewer looks for.
    pub const fn focus(self) -> &'static str {
        match self {
            Self::Correctness => {
                "concrete correctness, error-handling, and security/credential/isolation invariant failures in the changed behavior"
            }
            Self::Compatibility => {
                "concrete cross-file, wire-protocol, host, and caller compatibility failures"
            }
        }
    }
}

/// A finding that a concern reviewer reported, for the verifier to confirm or reject. Its ID is
/// `<concern>.<n>`.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub concern: Concern,
    #[serde(flatten)]
    pub finding: ReviewFinding,
}

pub fn candidates(reviews: Vec<(Concern, Vec<ReviewFinding>)>) -> Vec<Candidate> {
    reviews
        .into_iter()
        .flat_map(|(concern, findings)| {
            findings
                .into_iter()
                .enumerate()
                .map(move |(index, finding)| Candidate {
                    concern,
                    finding: ReviewFinding {
                        id: format!("{concern}.{}", index + 1),
                        previous: None,
                        ..finding
                    },
                })
        })
        .collect()
}

/// Checks that the verifier decided every candidate once, with a reason, and that each of its
/// findings keeps a candidate. The findings that more concerns support come first.
pub fn verified(
    candidates: &[Candidate],
    findings: Vec<ReviewFinding>,
    verification: Vec<VerifiedCandidate>,
) -> Result<(Vec<ReviewFinding>, Vec<VerifiedCandidate>), String> {
    if verification.len() != candidates.len() {
        return Err("the verifier must decide every candidate once".to_owned());
    }
    let mut support = vec![HashSet::new(); findings.len()];
    let mut kept = vec![false; findings.len()];
    let mut seen = HashSet::new();
    for entry in &verification {
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.finding.id == entry.id)
            .filter(|_| seen.insert(&entry.id))
            .ok_or_else(|| {
                format!(
                    "the verifier decided {:?} more than once or no such candidate",
                    entry.id
                )
            })?;
        if entry.reason.trim().is_empty() {
            return Err(format!("the verifier gave no reason for {:?}", entry.id));
        }
        let into = entry
            .merged_into
            .and_then(|n| usize::try_from(n).ok()?.checked_sub(1))
            .filter(|&index| index < findings.len());
        let index = match (entry.decision, into) {
            (CandidateDecision::Rejected, None) if entry.merged_into.is_none() => continue,
            (CandidateDecision::Kept | CandidateDecision::Duplicate, Some(index)) => index,
            _ => {
                return Err(format!(
                    "the verifier's {} decision on {:?} names finding {:?}",
                    entry.decision.as_str(),
                    entry.id,
                    entry.merged_into
                ));
            }
        };
        support[index].insert(candidate.concern);
        kept[index] |= entry.decision == CandidateDecision::Kept;
    }
    if kept.contains(&false) {
        return Err("the verifier reported a finding that keeps no candidate".to_owned());
    }
    let mut ranked: Vec<_> = findings.into_iter().enumerate().collect();
    ranked.sort_by_key(|(index, _)| Reverse(support[*index].len()));
    let mut position = vec![0; ranked.len()];
    for (at, (index, _)) in (1..).zip(&ranked) {
        position[*index] = at;
    }
    let verification = verification
        .into_iter()
        .map(|entry| VerifiedCandidate {
            merged_into: entry.merged_into.map(|n| position[n as usize - 1]),
            ..entry
        })
        .collect();
    Ok((ranked.into_iter().map(|(_, f)| f).collect(), verification))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FindingCategory, FindingSeverity};
    use CandidateDecision::{Duplicate, Kept, Rejected};
    use ReviewMode::{Auto, Single, Split};

    #[test]
    fn only_a_complex_risky_or_large_change_is_split_unless_the_mode_is_forced() {
        let min = NonZeroU64::new(600);
        let label = |name: &str| SelectedBy::Label {
            label: name.to_owned(),
        };
        let lines = SelectedBy::Lines { threshold: min };
        let (one, split) = (ReviewStrategy::Single, ReviewStrategy::Split);
        let expect = |mode, by, lines| ModeSelection { mode, by, lines };
        const FLOORS: &[RiskFloor] = &[RiskFloor::Contract, RiskFloor::SecurityIsolation];
        let floors = SelectedBy::RiskFloor {
            risk_floors: FLOORS.to_vec(),
        };
        type Row<'a> = (
            &'a str,
            ReviewMode,
            Option<NonZeroU64>,
            &'a [&'a str],
            &'a [RiskFloor],
            bool,
            ModeSelection,
        );
        let rows: [Row<'_>; 18] = [
            (
                "high label",
                Auto,
                min,
                &["complexity: high"],
                &[],
                false,
                expect(split, label("complexity: high"), 1),
            ),
            (
                "xhigh wins over low",
                Auto,
                min,
                &["complexity: low", "complexity: xhigh"],
                &[],
                false,
                expect(split, label("complexity: xhigh"), 1),
            ),
            (
                "low label",
                Auto,
                min,
                &["complexity: low"],
                &[],
                false,
                expect(one, label("complexity: low"), 900),
            ),
            (
                "medium label",
                Auto,
                min,
                &["complexity: medium"],
                &[],
                false,
                expect(one, label("complexity: medium"), 900),
            ),
            (
                "label without a threshold",
                Auto,
                None,
                &["complexity: high"],
                &[],
                false,
                expect(split, label("complexity: high"), 1),
            ),
            (
                "label on docs",
                Auto,
                min,
                &["complexity: high"],
                &[],
                true,
                expect(split, label("complexity: high"), 1),
            ),
            (
                "docs only",
                Auto,
                min,
                &[],
                &[],
                true,
                expect(one, SelectedBy::Docs, 900),
            ),
            (
                "at the threshold",
                Auto,
                min,
                &[],
                &[],
                false,
                expect(split, lines.clone(), 600),
            ),
            (
                "below the threshold",
                Auto,
                min,
                &[],
                &[],
                false,
                expect(one, lines, 599),
            ),
            (
                "no threshold",
                Auto,
                None,
                &[],
                &[],
                false,
                expect(one, SelectedBy::Lines { threshold: None }, 9_000),
            ),
            (
                "forced single",
                Single,
                min,
                &["complexity: high"],
                &[],
                false,
                expect(one, SelectedBy::Config, 900),
            ),
            (
                "forced split",
                Split,
                None,
                &["complexity: low"],
                &[],
                true,
                expect(split, SelectedBy::Config, 1),
            ),
            (
                "risk floors on a small change",
                Auto,
                min,
                &[],
                FLOORS,
                false,
                expect(split, floors.clone(), 73),
            ),
            (
                "risk floors on docs",
                Auto,
                None,
                &[],
                FLOORS,
                true,
                expect(split, floors.clone(), 20),
            ),
            (
                "risk floors above the threshold",
                Auto,
                min,
                &[],
                FLOORS,
                false,
                expect(split, floors, 900),
            ),
            (
                "low label over risk floors",
                Auto,
                min,
                &["complexity: low"],
                FLOORS,
                false,
                expect(one, label("complexity: low"), 900),
            ),
            (
                "forced single over risk floors",
                Single,
                min,
                &[],
                FLOORS,
                false,
                expect(one, SelectedBy::Config, 900),
            ),
            (
                "forced split over risk floors",
                Split,
                min,
                &[],
                FLOORS,
                false,
                expect(split, SelectedBy::Config, 1),
            ),
        ];
        for (name, review_mode, min, labels, floors, docs, expected) in rows {
            let labels: Vec<_> = labels.iter().map(|label| (*label).to_owned()).collect();
            let selected =
                ModeSelection::select((review_mode, min), &labels, floors, docs, expected.lines);
            assert_eq!(selected, expected, "{name}");
        }
    }

    fn finding(title: &str) -> ReviewFinding {
        ReviewFinding {
            id: String::new(),
            severity: FindingSeverity::High,
            category: FindingCategory::Defect,
            path: None,
            line: None,
            title: title.to_owned(),
            body: String::new(),
            previous: None,
        }
    }

    fn decided(
        id: &str,
        decision: CandidateDecision,
        merged_into: Option<u32>,
    ) -> VerifiedCandidate {
        VerifiedCandidate {
            id: id.to_owned(),
            decision,
            reason: "because".to_owned(),
            merged_into,
        }
    }

    #[test]
    fn the_verifier_accounts_for_every_candidate_and_keeps_each_finding() {
        let candidates = candidates(vec![
            (Concern::Correctness, vec![finding("a")]),
            (
                Concern::Compatibility,
                vec![finding("b"), finding("a again")],
            ),
        ]);
        let ids: Vec<_> = candidates.iter().map(|c| c.finding.id.as_str()).collect();
        assert_eq!(ids, ["correctness.1", "compatibility.1", "compatibility.2"]);

        let (findings, verification) = verified(
            &candidates,
            vec![finding("B"), finding("A")],
            vec![
                decided("compatibility.1", Kept, Some(1)),
                decided("correctness.1", Kept, Some(2)),
                decided("compatibility.2", Duplicate, Some(2)),
            ],
        )
        .unwrap();
        let titles: Vec<_> = findings.iter().map(|f| f.title.as_str()).collect();
        assert_eq!(titles, ["A", "B"]);
        let into: Vec<_> = verification.iter().map(|v| v.merged_into).collect();
        assert_eq!(into, [Some(2), Some(1), Some(1)]);

        let refused: [(&str, usize, Vec<VerifiedCandidate>); 7] = [
            (
                "a candidate left out",
                1,
                vec![decided("correctness.1", Kept, Some(1))],
            ),
            (
                "an unknown candidate",
                1,
                vec![
                    decided("correctness.1", Kept, Some(1)),
                    decided("compatibility.1", Rejected, None),
                    decided("compatibility.9", Rejected, None),
                ],
            ),
            (
                "a candidate decided twice",
                1,
                vec![
                    decided("correctness.1", Kept, Some(1)),
                    decided("correctness.1", Rejected, None),
                    decided("compatibility.1", Rejected, None),
                ],
            ),
            (
                "a rejection merged into a finding",
                1,
                vec![
                    decided("correctness.1", Kept, Some(1)),
                    decided("compatibility.1", Rejected, Some(1)),
                    decided("compatibility.2", Rejected, None),
                ],
            ),
            (
                "a kept candidate without its finding",
                1,
                vec![
                    decided("correctness.1", Kept, Some(2)),
                    decided("compatibility.1", Rejected, None),
                    decided("compatibility.2", Rejected, None),
                ],
            ),
            (
                "a finding with only duplicates",
                1,
                vec![
                    decided("correctness.1", Duplicate, Some(1)),
                    decided("compatibility.1", Rejected, None),
                    decided("compatibility.2", Rejected, None),
                ],
            ),
            (
                "no reason",
                0,
                vec![
                    VerifiedCandidate {
                        reason: " ".to_owned(),
                        ..decided("correctness.1", Rejected, None)
                    },
                    decided("compatibility.1", Rejected, None),
                    decided("compatibility.2", Rejected, None),
                ],
            ),
        ];
        for (name, count, verification) in refused {
            let findings = vec![finding("x"); count];
            assert!(
                verified(&candidates, findings, verification).is_err(),
                "{name}"
            );
        }
    }
}
